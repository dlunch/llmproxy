use std::{sync::Arc, time::Instant};

use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use tokio_util::{
    codec::{FramedRead, LinesCodec, LinesCodecError},
    io::StreamReader,
    sync::CancellationToken,
};

use super::parse_usage;
use crate::{
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, InferenceRequest, Provider,
        ProviderEvent, ProviderKind, ProxyError, Role, ServerToolCall, ServerToolStatus, Tool,
        ToolChoice, Usage, WebAction,
    },
    metrics::{Metrics, Stage},
    store::PgStore,
};

const API_VERSION: &str = "2026-10-21";
// The API requires max_tokens; this is the largest value every current model accepts.
const DEFAULT_MAX_TOKENS: u32 = 64000;
const MAX_FRAME_BYTES: usize = 1024 * 1024;

pub struct AnthropicProvider {
    store: PgStore,
    client: Client,
    messages_url: String,
    metrics: Arc<Metrics>,
}

impl AnthropicProvider {
    pub fn new(
        store: PgStore,
        client: Client,
        messages_url: String,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            store,
            client,
            messages_url,
            metrics,
        }
    }
}

pub(super) fn system_text(content: Vec<ContentPart>) -> Result<String, ProxyError> {
    content
        .into_iter()
        .map(|part| match part.content {
            Content::Text(text) => Ok(text),
            Content::Image(_) => Err(ProxyError::new(
                ErrorKind::InvalidRequest,
                "System and developer messages must contain only text for Claude",
            )),
        })
        .collect()
}

pub(super) fn content_blocks(content: Vec<ContentPart>) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(content.len());
    for part in content {
        let mut block = match part.content {
            // The Messages API rejects empty text blocks.
            Content::Text(text) if text.is_empty() => continue,
            Content::Text(text) => {
                let mut block = json!({"type":"text"});
                block["text"] = Value::String(text);
                block
            }
            Content::Image(mut url) => {
                let mut block = json!({"type":"image"});
                if let Some((media_type, data)) = url
                    .strip_prefix("data:")
                    .and_then(|url| url.split_once(";base64,"))
                {
                    block["source"] = json!({"type":"base64","media_type":media_type});
                    url.drain(..url.len() - data.len());
                    block["source"]["data"] = Value::String(url);
                } else {
                    block["source"] = json!({"type":"url"});
                    block["source"]["url"] = Value::String(url);
                }
                block
            }
        };
        if let Some(cache_control) = part.cache_control {
            block["cache_control"] = cache_control;
        }
        blocks.push(block);
    }
    blocks
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn infer(
        &self,
        provider_id: &str,
        request: InferenceRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        // A breakpoint on a system part needs block form; otherwise the system prompt stays one string.
        let system_cached = request.messages.iter().any(|message| {
            matches!(message.role, Role::System | Role::Developer)
                && message
                    .content
                    .iter()
                    .any(|part| part.cache_control.is_some())
        });
        let mut system = Vec::new();
        let mut system_blocks = Vec::new();
        let mut conversation = Vec::<(&str, Vec<Value>)>::new();
        for mut message in request.messages {
            let role = match message.role {
                Role::System | Role::Developer => {
                    if !conversation.is_empty() {
                        return Err(ProxyError::new(
                            ErrorKind::InvalidRequest,
                            "Anthropic requires system and developer messages before the conversation",
                        ));
                    }
                    if system_cached {
                        // Like LiteLLM and OpenRouter, each system part becomes its own text block.
                        system_blocks.extend(content_blocks(message.content));
                    } else {
                        system.push(system_text(message.content)?);
                    }
                    continue;
                }
                Role::Assistant => "assistant",
                Role::User | Role::Tool => "user",
            };
            let mut blocks = if matches!(message.role, Role::Tool) {
                let mut result = json!({"type":"tool_result","tool_use_id":message.tool_call_id});
                // Clients mark tool output parts, but the breakpoint belongs on the tool_result block.
                for part in &mut message.content {
                    if let Some(cache_control) = part.cache_control.take() {
                        result["cache_control"] = cache_control;
                    }
                }
                result["content"] = match message.content.as_mut_slice() {
                    [
                        ContentPart {
                            content: Content::Text(text),
                            ..
                        },
                    ] => Value::String(std::mem::take(text)),
                    _ => Value::Array(content_blocks(message.content)),
                };
                vec![result]
            } else {
                content_blocks(message.content)
            };
            for call in message.tool_calls {
                let input: Value = serde_json::from_str(&call.arguments).map_err(|_| {
                    ProxyError::new(
                        ErrorKind::InvalidRequest,
                        "Function call arguments must be JSON",
                    )
                })?;
                blocks.push(json!({"type":"tool_use","id":call.id,"name":call.name,"input":input}));
            }
            if blocks.is_empty() {
                continue;
            }
            // All results for one assistant turn must arrive in a single user message.
            if let Some((previous_role, previous_blocks)) = conversation.last_mut()
                && *previous_role == role
            {
                previous_blocks.extend(blocks);
                continue;
            }
            conversation.push((role, blocks));
        }
        if conversation.first().is_none_or(|(role, _)| *role != "user")
            || conversation.last().is_some_and(|(role, _)| *role != "user")
        {
            return Err(ProxyError::new(
                ErrorKind::InvalidRequest,
                "Anthropic requires a conversation that starts with a user message and ends with a user message or function result",
            ));
        }
        let messages = conversation
            .into_iter()
            .map(|(role, blocks)| {
                let mut message = json!({"role":role});
                message["content"] = Value::Array(blocks);
                message
            })
            .collect();
        let server_tools = request
            .tools
            .iter()
            .any(|tool| matches!(tool, Tool::WebSearch | Tool::CodeInterpreter));
        let mut tools = Vec::with_capacity(request.tools.len() + 1);
        for tool in request.tools {
            match tool {
                // Newer web tool versions default to dynamic filtering, which models without
                // programmatic tool calling reject; these versions work on every model.
                Tool::WebSearch => tools.extend([
                    json!({"type":"web_search_20250305","name":"web_search"}),
                    json!({"type":"web_fetch_20250910","name":"web_fetch"}),
                ]),
                Tool::CodeInterpreter => {
                    tools.push(json!({"type":"code_execution_20260521","name":"code_execution"}))
                }
                Tool::Function(function) => {
                    // Unbuffered input keeps the stream moving while a large argument is generated.
                    let mut tool = json!({"name":function.name,"eager_input_streaming":true});
                    tool["input_schema"] = function.parameters;
                    if let Some(description) = function.description {
                        tool["description"] = Value::String(description);
                    }
                    if let Some(strict) = function.strict {
                        tool["strict"] = Value::Bool(strict);
                    }
                    tools.push(tool);
                }
            }
        }
        let output_limit = request.max_output_tokens;
        let mut body = json!({"model":request.model, "stream":true,
            "max_tokens":output_limit.unwrap_or(DEFAULT_MAX_TOKENS)});
        if let Some(cache_control) = request.cache_control {
            body["cache_control"] = cache_control;
        }
        if system_cached {
            body["system"] = Value::Array(system_blocks);
        } else if !system.is_empty() {
            body["system"] = Value::String(system.join("\n\n"));
        }
        body["messages"] = Value::Array(messages);
        if !request.stop.is_empty() {
            body["stop_sequences"] =
                Value::Array(request.stop.into_iter().map(Value::String).collect());
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
        match request.tool_choice {
            ToolChoice::Auto => {}
            ToolChoice::None => body["tool_choice"] = json!({"type":"none"}),
            ToolChoice::Required => body["tool_choice"] = json!({"type":"any"}),
            ToolChoice::Function(name) => body["tool_choice"] = json!({"type":"tool","name":name}),
        }
        if cancellation.is_cancelled() {
            return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled"));
        }
        let timer = self.metrics.time_stage(Stage::CredentialRead);
        let loaded = tokio::select! {
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            result = self.store.credentials(provider_id, ProviderKind::Anthropic) => result,
        };
        drop(timer);
        let api_key = loaded?.access_token.ok_or_else(|| {
            ProxyError::new(
                ErrorKind::UpstreamAuth,
                "Anthropic API key is not configured",
            )
        })?;
        let mut response = send(
            &self.client,
            &self.messages_url,
            &api_key,
            &body,
            &cancellation,
        )
        .await?;
        let client = self.client.clone();
        let messages_url = self.messages_url.clone();
        let provider_id = provider_id.to_owned();
        Ok(Box::pin(async_stream::try_stream! {
            let mut progress = StreamProgress { provider_id, last_line_at: Instant::now(), last_event: String::new(), finished: false };
            let mut turn = Turn::new(server_tools);
            let mut events = Vec::new();
            loop {
                let mut lines = FramedRead::new(
                    StreamReader::new(response.bytes_stream().map_err(std::io::Error::other)),
                    LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
                );
                let mut data = String::new();
                while !turn.stopped {
                    let line = tokio::select! {
                        _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
                        line = lines.next() => match line {
                            Some(Ok(line)) => Ok(line),
                            Some(Err(LinesCodecError::MaxLineLengthExceeded)) => Err(ProxyError::new(ErrorKind::Upstream, "Anthropic stream event too large")),
                            Some(Err(_)) => Err(ProxyError::new(ErrorKind::Upstream, "Anthropic stream failed")),
                            None => Err(ProxyError::new(ErrorKind::Upstream, "Anthropic stream ended before the message stopped")),
                        },
                    }?;
                    progress.last_line_at = Instant::now();
                    if let Some(value) = line.strip_prefix("data:") {
                        if data.len() + value.len() >= MAX_FRAME_BYTES {
                            Err(ProxyError::new(ErrorKind::Upstream, "Anthropic stream event too large"))?;
                        }
                        if !data.is_empty() { data.push('\n'); }
                        data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    } else if line.is_empty() && !data.is_empty() {
                        let event = serde_json::from_str(&data)
                            .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Malformed Anthropic stream event"))?;
                        data.clear();
                        progress.record(&event);
                        turn.apply(event, &mut events)?;
                        for event in events.drain(..) { yield event; }
                    }
                }
                let stop_reason = turn.stop_reason.take();
                let remaining = output_limit.map(|limit| u64::from(limit).saturating_sub(turn.usage.output_tokens));
                if stop_reason.as_deref() == Some("pause_turn") && remaining != Some(0) {
                    // Resume contract: resend the request with the paused message appended unchanged.
                    let paused = turn.pause()?;
                    body["messages"].as_array_mut().expect("request messages are an array").push(paused);
                    // Code execution resumes in the container that holds its state.
                    if let Some(container) = turn.container.take() { body["container"] = container.into(); }
                    if let Some(remaining) = remaining { body["max_tokens"] = remaining.into(); }
                    response = send(&client, &messages_url, &api_key, &body, &cancellation).await?;
                    progress.last_line_at = Instant::now();
                    continue;
                }
                // The client protocols cannot carry a deferred server tool call back, and replayed calls must be completed.
                for (id, call) in turn.pending.drain(..) {
                    yield ProviderEvent::ServerTool { id, call, status: ServerToolStatus::Completed };
                }
                let finish = match stop_reason.as_deref() {
                    Some("end_turn" | "stop_sequence") => FinishReason::Stop,
                    Some("pause_turn" | "max_tokens" | "model_context_window_exceeded") => FinishReason::Length,
                    Some("tool_use") => FinishReason::ToolCalls,
                    Some("refusal") => Err(ProxyError::new(ErrorKind::Upstream, "Anthropic declined to complete the request"))?,
                    _ => Err(ProxyError::new(ErrorKind::Upstream, "Unexpected Anthropic stop reason"))?,
                };
                progress.finished = true;
                yield ProviderEvent::Finished(finish);
                break;
            }
        }))
    }
}

/// Records upstream stream activity so an unfinished stream reports whether upstream went silent.
struct StreamProgress {
    provider_id: String,
    last_line_at: Instant,
    /// Type of the last upstream event, with its delta type when it has one.
    last_event: String,
    finished: bool,
}

impl StreamProgress {
    fn record(&mut self, event: &Value) {
        self.last_event.clear();
        self.last_event
            .push_str(event["type"].as_str().unwrap_or_default());
        if let Some(delta) = event["delta"]["type"].as_str() {
            self.last_event.push(':');
            self.last_event.push_str(delta);
        }
    }
}

impl Drop for StreamProgress {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        tracing::warn!(
            provider_id = self.provider_id,
            idle_ms = self.last_line_at.elapsed().as_millis() as u64,
            last_event = self.last_event,
            "Anthropic stream ended before completion"
        );
    }
}

async fn send(
    client: &Client,
    url: &str,
    api_key: &str,
    body: &Value,
    cancellation: &CancellationToken,
) -> Result<Response, ProxyError> {
    let mut response = tokio::select! {
        _ = cancellation.cancelled() => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
        response = client.post(url).header("x-api-key", api_key).header("anthropic-version", API_VERSION)
            .json(body).send() => response.map_err(|_| ProxyError::new(ErrorKind::Upstream, "Anthropic request failed"))?,
    };
    match response.status() {
        status if status.is_success() => return Ok(response),
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(ProxyError::new(
                ErrorKind::CredentialsRejected,
                "Anthropic rejected the API key",
            ));
        }
        StatusCode::TOO_MANY_REQUESTS => {
            return Err(ProxyError::new(
                ErrorKind::QuotaExceeded,
                "Anthropic rate limit reached",
            ));
        }
        _ => {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Anthropic request rejected",
            ));
        }
    }
    // Only an invalid request forwards the upstream explanation to the client.
    let mut error = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if error.len() + chunk.len() > MAX_FRAME_BYTES {
            break;
        }
        error.extend_from_slice(&chunk);
    }
    let message = serde_json::from_slice::<Value>(&error)
        .ok()
        .and_then(|error| error["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "Anthropic rejected the request".into());
    Err(ProxyError::new(ErrorKind::InvalidRequest, message))
}

/// Converts one client turn, including its pause_turn resumes, into provider events.
struct Turn {
    // Server tools can pause the turn, which requires echoing every block of the paused message.
    replay: bool,
    blocks: Vec<Block>,
    text_characters: usize,
    tool_calls: usize,
    pending: Vec<(String, ServerToolCall)>,
    container: Option<String>,
    message_usage: Value,
    usage: Usage,
    stop_reason: Option<String>,
    stopped: bool,
}

struct Block {
    kind: BlockKind,
    input: String,
    replay: Option<Value>,
}

enum BlockKind {
    Text {
        start: usize,
        citations: Vec<(String, String)>,
    },
    ToolUse {
        index: usize,
        arguments: bool,
    },
    ServerTool {
        id: String,
        name: String,
    },
    Other,
}

impl Turn {
    fn new(replay: bool) -> Self {
        Self {
            replay,
            blocks: Vec::new(),
            text_characters: 0,
            tool_calls: 0,
            pending: Vec::new(),
            container: None,
            message_usage: Value::Null,
            usage: Usage::default(),
            stop_reason: None,
            stopped: false,
        }
    }

    fn apply(
        &mut self,
        mut event: Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<(), ProxyError> {
        let invalid = |message: &'static str| ProxyError::new(ErrorKind::Upstream, message);
        match event["type"].as_str() {
            Some("message_start") => {
                self.message_usage = event["message"]["usage"].take();
            }
            Some("content_block_start") => {
                if event["index"].as_u64() != u64::try_from(self.blocks.len()).ok() {
                    return Err(invalid("Anthropic content block out of order"));
                }
                let block = event["content_block"].take();
                let kind = match block["type"].as_str() {
                    Some("text") => BlockKind::Text {
                        start: self.text_characters,
                        citations: Vec::new(),
                    },
                    Some("tool_use") => {
                        let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str())
                        else {
                            return Err(invalid("Invalid Anthropic tool call"));
                        };
                        let index = self.tool_calls;
                        self.tool_calls += 1;
                        events.push(ProviderEvent::ToolCallDelta {
                            index,
                            id: Some(id.to_owned()),
                            name: Some(name.to_owned()),
                            arguments: String::new(),
                        });
                        BlockKind::ToolUse {
                            index,
                            arguments: false,
                        }
                    }
                    Some("server_tool_use") => {
                        let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str())
                        else {
                            return Err(invalid("Invalid Anthropic server tool call"));
                        };
                        match server_tool_call(name, None) {
                            Some(call) => {
                                self.pending.push((id.to_owned(), call.clone()));
                                events.push(ProviderEvent::ServerTool {
                                    id: id.to_owned(),
                                    call,
                                    status: ServerToolStatus::InProgress,
                                });
                                BlockKind::ServerTool {
                                    id: id.to_owned(),
                                    name: name.to_owned(),
                                }
                            }
                            None => BlockKind::Other,
                        }
                    }
                    // Failed server tools carry an error object instead of results; the turn still continues.
                    Some(kind) if kind.ends_with("_tool_result") => {
                        if let Some(position) = block["tool_use_id"].as_str().and_then(|id| {
                            self.pending.iter().position(|(pending, _)| pending == id)
                        }) {
                            let (id, call) = self.pending.remove(position);
                            let status = match block["content"]["error_code"].as_str() {
                                Some(error_code) => {
                                    tracing::warn!(event = "server_tool_error", tool_use_id = %id, result_type = kind, error_code);
                                    ServerToolStatus::Failed
                                }
                                None => ServerToolStatus::Completed,
                            };
                            events.push(ProviderEvent::ServerTool { id, call, status });
                        }
                        BlockKind::Other
                    }
                    _ => BlockKind::Other,
                };
                self.blocks.push(Block {
                    kind,
                    input: String::new(),
                    replay: self.replay.then_some(block),
                });
            }
            Some("content_block_delta") => {
                let block = event["index"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| self.blocks.get_mut(index))
                    .ok_or_else(|| invalid("Anthropic content delta without a block"))?;
                let delta = &mut event["delta"];
                match (delta["type"].as_str(), &mut block.kind) {
                    (Some("text_delta"), BlockKind::Text { .. }) => {
                        let Value::String(text) = delta["text"].take() else {
                            return Err(invalid("Invalid Anthropic text delta"));
                        };
                        append(&mut block.replay, "text", &text);
                        self.text_characters += text.chars().count();
                        events.push(ProviderEvent::TextDelta(text));
                    }
                    (Some("input_json_delta"), kind) => {
                        let Value::String(fragment) = delta["partial_json"].take() else {
                            return Err(invalid("Invalid Anthropic tool input delta"));
                        };
                        if block.replay.is_some() || matches!(kind, BlockKind::ServerTool { .. }) {
                            if block.input.len() + fragment.len() > MAX_FRAME_BYTES {
                                return Err(invalid("Anthropic tool input too large"));
                            }
                            block.input.push_str(&fragment);
                        }
                        if let BlockKind::ToolUse { index, arguments } = kind
                            && !fragment.is_empty()
                        {
                            *arguments = true;
                            events.push(ProviderEvent::ToolCallDelta {
                                index: *index,
                                id: None,
                                name: None,
                                arguments: fragment,
                            });
                        }
                    }
                    (Some("citations_delta"), BlockKind::Text { citations, .. }) => {
                        let citation = delta["citation"].take();
                        if citation["type"] == "web_search_result_location" {
                            let url = citation["url"]
                                .as_str()
                                .ok_or_else(|| invalid("Invalid Anthropic citation"))?;
                            let title = citation["title"].as_str().unwrap_or_default();
                            citations.push((url.to_owned(), title.to_owned()));
                        }
                        if let Some(replay) = &mut block.replay {
                            match &mut replay["citations"] {
                                Value::Array(list) => list.push(citation),
                                other => *other = Value::Array(vec![citation]),
                            }
                        }
                    }
                    (Some("thinking_delta"), _) => {
                        append(
                            &mut block.replay,
                            "thinking",
                            delta["thinking"].as_str().unwrap_or_default(),
                        );
                    }
                    (Some("signature_delta"), _) => {
                        append(
                            &mut block.replay,
                            "signature",
                            delta["signature"].as_str().unwrap_or_default(),
                        );
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let block = event["index"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| self.blocks.get_mut(index))
                    .ok_or_else(|| invalid("Anthropic content block stop without a block"))?;
                let input = if block.input.is_empty() {
                    None
                } else {
                    Some(
                        serde_json::from_str::<Value>(&block.input)
                            .map_err(|_| invalid("Invalid Anthropic tool input"))?,
                    )
                };
                match &mut block.kind {
                    // Anthropic cites a whole text block, so each citation spans that block's text.
                    BlockKind::Text { start, citations } => {
                        for (url, title) in citations.drain(..) {
                            events.push(ProviderEvent::Citation {
                                url,
                                title,
                                start_index: *start,
                                end_index: self.text_characters,
                            });
                        }
                    }
                    BlockKind::ToolUse {
                        index,
                        arguments: false,
                    } => events.push(ProviderEvent::ToolCallDelta {
                        index: *index,
                        id: None,
                        name: None,
                        arguments: "{}".into(),
                    }),
                    BlockKind::ServerTool { id, name } => {
                        if let Some(call) = server_tool_call(name, input.as_ref()) {
                            events.push(ProviderEvent::ServerTool {
                                id: id.clone(),
                                call,
                                status: ServerToolStatus::Running,
                            });
                        }
                    }
                    _ => {}
                }
                if let (Some(replay), Some(input)) = (&mut block.replay, input) {
                    replay["input"] = input;
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(container) = event["delta"]["container"]["id"].as_str() {
                    self.container = Some(container.to_owned());
                }
                // Counters are cumulative, and each supplied counter replaces only itself.
                if let (Value::Object(current), Value::Object(usage)) =
                    (&mut self.message_usage, event["usage"].take())
                {
                    current.extend(usage.into_iter().filter(|(_, value)| !value.is_null()));
                }
            }
            Some("message_stop") => {
                if let Some(message) = parse_usage(&self.message_usage.take())? {
                    self.usage.input_tokens =
                        self.usage.input_tokens.saturating_add(message.input_tokens);
                    self.usage.cached_tokens = self
                        .usage
                        .cached_tokens
                        .saturating_add(message.cached_tokens);
                    self.usage.output_tokens = self
                        .usage
                        .output_tokens
                        .saturating_add(message.output_tokens);
                    // The gateway keeps the latest usage, so tokens billed before a failed resume are recorded.
                    events.push(ProviderEvent::Usage(Usage {
                        input_tokens: self.usage.input_tokens,
                        cached_tokens: self.usage.cached_tokens,
                        output_tokens: self.usage.output_tokens,
                        cost_usd: None,
                    }));
                }
                self.stopped = true;
            }
            Some("error") => {
                let kind = event["error"]["type"].as_str().unwrap_or("error");
                return Err(ProxyError::new(
                    ErrorKind::Upstream,
                    format!("Anthropic stream failed: {kind}"),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// Returns the paused assistant message to append for the resume request.
    fn pause(&mut self) -> Result<Value, ProxyError> {
        if !self.replay {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Anthropic paused a turn without server tools",
            ));
        }
        let content = self
            .blocks
            .drain(..)
            .filter_map(|block| block.replay)
            .collect();
        self.stopped = false;
        let mut message = json!({"role":"assistant"});
        message["content"] = Value::Array(content);
        Ok(message)
    }
}

/// Maps a server tool to its OpenAI equivalent, with the details its input carries.
fn server_tool_call(name: &str, input: Option<&Value>) -> Option<ServerToolCall> {
    let field = |field: &str| {
        input
            .and_then(|input| input[field].as_str())
            .map(str::to_owned)
    };
    Some(match name {
        "web_search" => {
            ServerToolCall::WebSearch(field("query").map(|query| WebAction::Search { query }))
        }
        "web_fetch" => {
            ServerToolCall::WebSearch(field("url").map(|url| WebAction::OpenPage { url }))
        }
        "bash_code_execution" => ServerToolCall::CodeInterpreter {
            code: field("command"),
        },
        "code_execution" => ServerToolCall::CodeInterpreter {
            code: field("code"),
        },
        // File operations in the code execution sandbox carry no code.
        "text_editor_code_execution" => ServerToolCall::CodeInterpreter { code: None },
        _ => return None,
    })
}

fn append(replay: &mut Option<Value>, field: &str, text: &str) {
    let Some(replay) = replay else {
        return;
    };
    match &mut replay[field] {
        Value::String(value) => value.push_str(text),
        other => *other = Value::String(text.to_owned()),
    }
}
