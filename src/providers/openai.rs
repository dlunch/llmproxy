use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    check_api_response,
    codex::{self, CodexAuth},
    read_credentials, rejection,
};
use crate::{
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, ImageRequest, InferenceRequest,
        Provider, ProviderEvent, ProviderKind, ProxyError, Role, ServerToolCall, ServerToolStatus,
        Tool, ToolChoice, Usage, WebAction,
    },
    metrics::Metrics,
    store::PgStore,
};

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

pub enum OpenAiAuth {
    ApiKey,
    Codex(CodexAuth),
}

pub struct OpenAiProvider {
    store: PgStore,
    client: Client,
    auth: OpenAiAuth,
    responses_url: String,
    image_generations_url: String,
    image_edits_url: String,
    metrics: Arc<Metrics>,
}

// Image protocol follows openai/codex cc02805fc5bdf6690c3aae14678d5785c55909f8, codex-rs/codex-api/src/images.rs.
#[derive(Deserialize)]
struct ImageResponse {
    data: Vec<ImageData>,
    usage: Option<ImageUsage>,
}

#[derive(Deserialize)]
struct ImageData {
    b64_json: String,
}

#[derive(Deserialize)]
struct ImageUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    // OpenRouter uses the Chat Completions names and reports the charged amount.
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cost: Option<f64>,
}

impl OpenAiProvider {
    pub fn new(
        store: PgStore,
        client: Client,
        auth: OpenAiAuth,
        base_url: &str,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            store,
            client,
            auth,
            responses_url: format!("{base_url}/responses"),
            image_generations_url: format!("{base_url}/images/generations"),
            image_edits_url: format!("{base_url}/images/edits"),
            metrics,
        }
    }

    async fn send(
        &self,
        provider_id: &str,
        request: RequestBuilder,
        cancellation: &CancellationToken,
    ) -> Result<(Response, Option<i64>), ProxyError> {
        let (request, generation) = match &self.auth {
            OpenAiAuth::ApiKey => {
                let credentials = read_credentials(
                    &self.store,
                    &self.metrics,
                    provider_id,
                    ProviderKind::OpenAi,
                    cancellation,
                )
                .await?;
                let key = credentials.access_token.ok_or_else(|| {
                    ProxyError::new(ErrorKind::UpstreamAuth, "OpenAI API key is not configured")
                })?;
                (request.bearer_auth(key), None)
            }
            OpenAiAuth::Codex(auth) => {
                let credentials = auth
                    .request_credentials(&self.store, &self.metrics, provider_id, cancellation)
                    .await?;
                let (Some(token), Some(account_id)) =
                    (credentials.access_token, credentials.account_id)
                else {
                    return Err(ProxyError::new(
                        ErrorKind::UpstreamAuth,
                        "Codex credentials unavailable",
                    ));
                };
                (
                    request
                        .bearer_auth(token)
                        .header("ChatGPT-Account-ID", account_id)
                        .header("originator", "codex_cli_rs"),
                    Some(credentials.login_generation),
                )
            }
        };
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            response = request.send() => response.map_err(|_| ProxyError::new(ErrorKind::Upstream, "OpenAI request failed"))?,
        };
        let Some(login_generation) = generation else {
            return Ok((check_api_response(response, "OpenAI").await?, None));
        };
        self.store
            .save_quota(
                provider_id,
                login_generation,
                &codex::quota_headers(response.headers()),
            )
            .await?;
        if response.status().is_success() {
            return Ok((response, generation));
        }
        let kind = match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ErrorKind::CredentialsRejected,
            StatusCode::TOO_MANY_REQUESTS => ErrorKind::QuotaExceeded,
            _ => ErrorKind::Upstream,
        };
        Err(rejection(response, kind, "Codex request rejected".into()).await)
    }
}

fn content_parts(content: Vec<ContentPart>, text_type: &str, public_api: bool) -> Value {
    content
        .into_iter()
        .map(|part| match part.content {
            Content::Text(text) => {
                let mut part = json!({"type":text_type});
                part["text"] = Value::String(text);
                part
            }
            Content::Image(url) => {
                let mut part = json!({"type":"input_image"});
                if public_api {
                    part["detail"] = json!("auto");
                }
                part["image_url"] = Value::String(url);
                part
            }
        })
        .collect()
}

#[async_trait]
impl Provider for OpenAiProvider {
    async fn refresh_credentials(&self, provider_id: &str) -> Result<(), ProxyError> {
        match &self.auth {
            OpenAiAuth::ApiKey => Ok(()),
            OpenAiAuth::Codex(auth) => {
                auth.refresh_credentials(&self.store, &self.metrics, provider_id)
                    .await
            }
        }
    }

    async fn shutdown(&self) {
        if let OpenAiAuth::Codex(auth) = &self.auth {
            auth.shutdown().await;
        }
    }

    async fn generate_image(
        &self,
        provider_id: &str,
        mut request: ImageRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let images = std::mem::take(&mut request.images);
        let mut body = image_body(request);
        let mut url = &self.image_generations_url;
        if !images.is_empty() {
            url = &self.image_edits_url;
            body["images"] = images
                .into_iter()
                .map(|image| {
                    let mut reference = json!({});
                    reference["image_url"] = Value::String(image);
                    reference
                })
                .collect();
        }
        let mut upstream = self.client.post(url);
        if matches!(self.auth, OpenAiAuth::Codex(_)) {
            // Codex CLI sends its turn ID here; a proxied request is its own turn.
            upstream = upstream.header("x-codex-image-turn-id", uuid::Uuid::new_v4().to_string());
        }
        let upstream = upstream.json(&body);
        drop(body);
        // The gateway can reroute rejected requests only before it accepts the stream.
        let (response, _) = self.send(provider_id, upstream, &cancellation).await?;
        Ok(image_stream(response))
    }

    async fn infer(
        &self,
        provider_id: &str,
        request: InferenceRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let body = responses_body(request, matches!(self.auth, OpenAiAuth::ApiKey));
        let upstream = self
            .client
            .post(&self.responses_url)
            .header("Accept", "text/event-stream")
            .json(&body);
        drop(body);
        let (response, generation) = self.send(provider_id, upstream, &cancellation).await?;
        let quota =
            generation.map(|generation| (self.store.clone(), provider_id.to_owned(), generation));
        Ok(responses_stream(response, quota, cancellation))
    }
}

/// Leaves out reference images, which each API encodes differently.
pub(super) fn image_body(request: ImageRequest) -> Value {
    let mut body = json!({"model":request.model});
    body["prompt"] = Value::String(request.prompt);
    for (key, value) in [
        ("size", request.size),
        ("quality", request.quality),
        ("background", request.background),
    ] {
        if let Some(value) = value {
            body[key] = Value::String(value);
        }
    }
    body
}

pub(super) fn image_stream(mut response: Response) -> EventStream {
    Box::pin(async_stream::try_stream! {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await
            .map_err(|_| ProxyError::new(ErrorKind::Upstream, "OpenAI image response failed"))?
        {
            if body.len() + chunk.len() > MAX_IMAGE_RESPONSE_BYTES {
                Err(ProxyError::new(ErrorKind::Upstream, "OpenAI image response too large"))?;
            }
            body.extend_from_slice(&chunk);
        }
        let image: ImageResponse = serde_json::from_slice(&body)
            .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI image response"))?;
        let data = image.data.into_iter().next().map(|data| data.b64_json)
            .filter(|data| !data.is_empty())
            .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "OpenAI returned no image"))?;
        if let Some(usage) = image.usage
            && let (Some(input_tokens), Some(output_tokens)) =
                (usage.input_tokens.or(usage.prompt_tokens), usage.output_tokens.or(usage.completion_tokens))
        {
            yield ProviderEvent::Usage(Usage { input_tokens, output_tokens, cost_usd: usage.cost, ..Usage::default() });
        }
        yield ProviderEvent::Image(data);
        yield ProviderEvent::Finished(FinishReason::Stop);
    })
}

pub(super) fn responses_body(request: InferenceRequest, public_api: bool) -> Value {
    let mut input = Vec::with_capacity(request.messages.len());
    for mut message in request.messages {
        if matches!(message.role, Role::Tool) {
            let mut item = json!({"type":"function_call_output", "call_id":message.tool_call_id});
            item["output"] = match message.content.as_mut_slice() {
                [
                    ContentPart {
                        content: Content::Text(text),
                        ..
                    },
                ] => Value::String(std::mem::take(text)),
                _ => content_parts(message.content, "input_text", public_api),
            };
            input.push(item);
            continue;
        }
        let (role, content_type) = match message.role {
            Role::System if public_api => ("system", "input_text"),
            Role::System | Role::Developer => ("developer", "input_text"),
            Role::User => ("user", "input_text"),
            Role::Assistant => ("assistant", "output_text"),
            Role::Tool => unreachable!(),
        };
        if !message.content.is_empty() || message.tool_calls.is_empty() {
            let mut item = json!({"type":"message", "role":role});
            item["content"] = content_parts(message.content, content_type, public_api);
            input.push(item);
        }
        for call in message.tool_calls {
            input.push(json!({"type":"function_call", "call_id":call.id, "name":call.name, "arguments":call.arguments}));
        }
    }
    let tools: Vec<_> = request
        .tools
        .into_iter()
        .filter_map(|tool| match tool {
            Tool::CodeInterpreter => {
                public_api.then(|| json!({"type":"code_interpreter","container":{"type":"auto"}}))
            }
            Tool::WebSearch => Some(json!({"type":"web_search"})),
            Tool::Function(function) => {
                let mut tool = json!({"type":"function", "name":function.name});
                tool["parameters"] = function.parameters;
                if let Some(description) = function.description {
                    tool["description"] = json!(description);
                }
                if let Some(strict) = function.strict {
                    tool["strict"] = json!(strict);
                }
                Some(tool)
            }
        })
        .collect();
    let tool_choice = match request.tool_choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Function(name) => json!({"type":"function", "name":name}),
    };
    let mut body =
        json!({"model":request.model, "stream":true, "store":false, "parallel_tool_calls":false});
    if public_api {
        if let Some(limit) = request.max_output_tokens {
            body["max_output_tokens"] = json!(limit);
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = request.top_p {
            body["top_p"] = json!(top_p);
        }
    } else {
        body["reasoning"] = Value::Null;
        body["include"] = json!([]);
    }
    body["input"] = Value::Array(input);
    body["tools"] = Value::Array(tools);
    body["tool_choice"] = tool_choice;
    if let Some(key) = request.prompt_cache_key {
        body["prompt_cache_key"] = Value::String(key);
    }
    body
}

/// `quota` identifies the login whose Codex rate-limit events are saved.
pub(super) fn responses_stream(
    response: Response,
    quota: Option<(PgStore, String, i64)>,
    cancellation: CancellationToken,
) -> EventStream {
    Box::pin(async_stream::try_stream! {
        let mut chunks = response.bytes_stream();
        let mut line = Vec::new();
        let mut data = Vec::new();
        let mut terminated = false;
        let mut calls = HashMap::<String, FunctionState>::new();
        let mut text_parts = HashMap::<(u64, u64), (usize, usize)>::new();
        let mut text_characters = 0usize;
        'stream: loop {
            let next = tokio::select! {
                _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
                next = chunks.next() => Ok(next),
            }?;
            let Some(chunk) = next else { break; };
            let chunk = chunk.map_err(|_| ProxyError::new(ErrorKind::Upstream, "OpenAI stream failed"))?;
            for byte in chunk {
                if byte != b'\n' {
                    if line.len() + data.len() >= MAX_FRAME_BYTES {
                        Err(ProxyError::new(ErrorKind::Upstream, "OpenAI stream event too large"))?;
                    }
                    line.push(byte);
                    continue;
                }
                if line.last() == Some(&b'\r') { line.pop(); }
                if line.is_empty() {
                    if data.is_empty() { continue; }
                    let mut event: Value = serde_json::from_slice(&data)
                        .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Malformed OpenAI stream event"))?;
                    data.clear();
                    match event["type"].as_str() {
                        Some("response.output_text.delta") => {
                            let delta = match event["delta"].take() {
                                Value::String(delta) => delta,
                                _ => Err(ProxyError::new(ErrorKind::Upstream, "Malformed OpenAI text event"))?,
                            };
                            let characters = delta.chars().count();
                            if let (Some(output), Some(content)) = (event["output_index"].as_u64(), event["content_index"].as_u64()) {
                                let (start, length) = text_parts.entry((output, content)).or_insert((text_characters, 0));
                                if *start + *length != text_characters {
                                    Err(ProxyError::new(ErrorKind::Upstream, "Interleaved OpenAI text parts are unsupported"))?;
                                }
                                *length += characters;
                            }
                            text_characters += characters;
                            yield ProviderEvent::TextDelta(delta);
                        }
                        Some("response.output_item.added" | "response.output_item.done") => {
                            let item = &event["item"];
                            if item["type"] == "function_call" {
                                if let Some(delta) = function_item(item, &mut calls, event["type"] == "response.output_item.done")? {
                                    yield delta;
                                }
                            } else if matches!(item["type"].as_str(), Some("web_search_call" | "code_interpreter_call")) {
                                yield server_tool_item(&mut event["item"])?;
                            }
                        }
                        Some("response.function_call_arguments.delta" | "response.function_call_arguments.done") => {
                            let key = event["item_id"].as_str().ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI tool event"))?;
                            let call = calls.get_mut(key).ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "OpenAI tool arguments without call"))?;
                            let done = event["type"] == "response.function_call_arguments.done";
                            let arguments = event[if done {"arguments"} else {"delta"}].as_str()
                                .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI tool arguments"))?;
                            if let Some(delta) = call.append(arguments, done)? { yield delta; }
                        }
                        Some(kind) if kind.starts_with("response.web_search_call.") || kind.starts_with("response.code_interpreter_call.") => {
                            let status = match kind.rsplit('.').next() {
                                Some("in_progress") => ServerToolStatus::InProgress,
                                Some("searching" | "interpreting") => ServerToolStatus::Running,
                                Some("completed") => ServerToolStatus::Completed,
                                _ => continue,
                            };
                            let call = if kind.starts_with("response.web_search_call.") {
                                ServerToolCall::WebSearch(None)
                            } else {
                                ServerToolCall::CodeInterpreter { code: None }
                            };
                            let Value::String(id) = event["item_id"].take() else {
                                Err(ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI server tool event"))?
                            };
                            yield ProviderEvent::ServerTool { id, call, status };
                        }
                        Some("response.output_text.annotation.added") => {
                            let annotation = &event["annotation"];
                            if annotation["type"] == "url_citation" {
                                let part = event["output_index"].as_u64().zip(event["content_index"].as_u64())
                                    .and_then(|key| text_parts.get(&key))
                                    .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "OpenAI citation has no text part"))?;
                                yield citation(annotation, part.0, part.1)?;
                            }
                        }
                        Some("codex.rate_limits") => {
                            let Some((store, provider_id, generation)) = &quota else { continue; };
                            let windows = codex::quota_event(&event);
                            store.save_quota(provider_id, *generation, &windows).await?;
                        }
                        Some("response.completed" | "response.incomplete" | "response.failed") => {
                            if let Some(output) = event["response"]["output"].as_array() {
                                for item in output.iter().filter(|item| item["type"] == "function_call") {
                                    if let Some(delta) = function_item(item, &mut calls, true)? {
                                        yield delta;
                                    }
                                }
                            }
                            if let Some(usage) = event["response"].get("usage").filter(|usage| !usage.is_null()) {
                                let input_tokens = usage["input_tokens"].as_u64();
                                let output_tokens = usage["output_tokens"].as_u64();
                                let cached_tokens = match &usage["input_tokens_details"]["cached_tokens"] {
                                    Value::Null => Some(0),
                                    value => value.as_u64(),
                                };
                                if let (Some(input_tokens), Some(cached_tokens), Some(output_tokens)) = (input_tokens, cached_tokens, output_tokens) {
                                    yield ProviderEvent::Usage(Usage { input_tokens, cached_tokens, output_tokens, cost_usd: usage["cost"].as_f64() });
                                } else {
                                    Err(ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI usage"))?;
                                }
                            }
                            let finish = match event["type"].as_str() {
                                Some("response.completed") if event["response"].is_object() => {
                                    if calls.values().any(|call| !call.completed) {
                                        Err(ProxyError::new(ErrorKind::Upstream, "OpenAI response contains unfinished tool calls"))?;
                                    }
                                    if calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls }
                                },
                                Some("response.incomplete") if event["response"]["incomplete_details"]["reason"] == "max_output_tokens" => FinishReason::Length,
                                _ => Err(ProxyError::new(ErrorKind::Upstream, "OpenAI generation failed or incomplete"))?,
                            };
                            yield ProviderEvent::Finished(finish);
                            terminated = true;
                            break 'stream;
                        }
                        Some("error") => Err(ProxyError::new(ErrorKind::Upstream, "OpenAI generation failed"))?,
                        _ => {},
                    }
                } else if let Some(value) = line.strip_prefix(b"data:") {
                    let value = value.strip_prefix(b" ").unwrap_or(value);
                    if !data.is_empty() { data.push(b'\n'); }
                    data.extend_from_slice(value);
                }
                line.clear();
            }
        }
        if !terminated { Err(ProxyError::new(ErrorKind::Upstream, "OpenAI stream ended without a terminal event"))?; }
    })
}

struct FunctionState {
    index: usize,
    id: String,
    name: String,
    arguments: String,
    completed: bool,
}

impl FunctionState {
    fn append(&mut self, arguments: &str, done: bool) -> Result<Option<ProviderEvent>, ProxyError> {
        let delta = if done {
            arguments.strip_prefix(&self.arguments).ok_or_else(|| {
                ProxyError::new(ErrorKind::Upstream, "Inconsistent OpenAI tool arguments")
            })?
        } else {
            if self.completed {
                return Err(ProxyError::new(
                    ErrorKind::Upstream,
                    "OpenAI tool arguments after completion",
                ));
            }
            arguments
        };
        if self.arguments.len() + delta.len() > MAX_FRAME_BYTES {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "OpenAI tool arguments too large",
            ));
        }
        self.completed |= done;
        if delta.is_empty() {
            return Ok(None);
        }
        let delta = delta.to_owned();
        self.arguments.push_str(&delta);
        Ok(Some(ProviderEvent::ToolCallDelta {
            index: self.index,
            id: None,
            name: None,
            arguments: delta,
        }))
    }
}

fn function_item(
    item: &Value,
    calls: &mut HashMap<String, FunctionState>,
    done: bool,
) -> Result<Option<ProviderEvent>, ProxyError> {
    let (Some(key), Some(id), Some(name), Some(arguments)) = (
        item["id"].as_str(),
        item["call_id"].as_str(),
        item["name"].as_str(),
        item["arguments"].as_str(),
    ) else {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "Invalid OpenAI function call",
        ));
    };
    if let Some(call) = calls.get_mut(key) {
        if call.id != id || call.name != name {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Inconsistent OpenAI function call",
            ));
        }
        return call.append(arguments, done);
    }
    if arguments.len() > MAX_FRAME_BYTES {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "OpenAI tool arguments too large",
        ));
    }
    let index = calls.len();
    calls.insert(
        key.to_owned(),
        FunctionState {
            index,
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
            completed: done,
        },
    );
    Ok(Some(ProviderEvent::ToolCallDelta {
        index,
        id: Some(id.to_owned()),
        name: Some(name.to_owned()),
        arguments: arguments.to_owned(),
    }))
}

fn server_tool_item(item: &mut Value) -> Result<ProviderEvent, ProxyError> {
    let Value::String(id) = item["id"].take() else {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "Invalid OpenAI server tool call",
        ));
    };
    let status = match item["status"].as_str() {
        Some("in_progress") => ServerToolStatus::InProgress,
        Some("searching" | "interpreting") => ServerToolStatus::Running,
        Some("completed") => ServerToolStatus::Completed,
        Some("failed" | "incomplete") => ServerToolStatus::Failed,
        _ => {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Invalid OpenAI server tool status",
            ));
        }
    };
    if item["type"] == "code_interpreter_call" {
        let code = match item["code"].take() {
            Value::Null => None,
            Value::String(code) => Some(code),
            _ => {
                return Err(ProxyError::new(
                    ErrorKind::Upstream,
                    "Invalid OpenAI interpreter code",
                ));
            }
        };
        return Ok(ProviderEvent::ServerTool {
            id,
            call: ServerToolCall::CodeInterpreter { code },
            status,
        });
    }
    let action = &item["action"];
    let field = |field: &str| action[field].as_str().map(str::to_owned);
    let action = match action["type"].as_str() {
        Some("search") => field("query").map(|query| WebAction::Search { query }),
        Some("open_page") => field("url").map(|url| WebAction::OpenPage { url }),
        Some("find_in_page") => field("url")
            .zip(field("pattern"))
            .map(|(url, pattern)| WebAction::FindInPage { url, pattern }),
        _ => None,
    };
    Ok(ProviderEvent::ServerTool {
        id,
        call: ServerToolCall::WebSearch(action),
        status,
    })
}

fn citation(
    annotation: &Value,
    offset: usize,
    text_length: usize,
) -> Result<ProviderEvent, ProxyError> {
    let (Some(url), Some(title), Some(start), Some(end)) = (
        annotation["url"].as_str(),
        annotation["title"].as_str(),
        annotation["start_index"].as_u64(),
        annotation["end_index"].as_u64(),
    ) else {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "Invalid OpenAI citation",
        ));
    };
    let start_index = usize::try_from(start)
        .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI citation"))?;
    let end_index = usize::try_from(end)
        .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Invalid OpenAI citation"))?;
    if start_index > end_index || end_index > text_length {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "Invalid OpenAI citation",
        ));
    }
    Ok(ProviderEvent::Citation {
        url: url.to_owned(),
        title: title.to_owned(),
        start_index: start_index + offset,
        end_index: end_index + offset,
    })
}
