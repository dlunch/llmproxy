use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt};
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::{
    codec::{FramedRead, LinesCodec, LinesCodecError},
    io::StreamReader,
    sync::CancellationToken,
};

use super::{check_api_response, openai, rejection};
use crate::{
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, ImageRequest, InferenceRequest,
        Provider, ProviderEvent, ProxyError, Role, Tool, ToolChoice, UpstreamApi, Usage,
    },
    metrics::{Metrics, Stage},
    store::{CompatibleEndpoint, PgStore},
};

const NAME: &str = "OpenAI-compatible API";
const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Serves providers that each store their own base URL and protocol.
pub struct OpenAiCompatibleProvider {
    store: PgStore,
    client: Client,
    metrics: Arc<Metrics>,
}

impl OpenAiCompatibleProvider {
    pub fn new(store: PgStore, client: Client, metrics: Arc<Metrics>) -> Self {
        Self {
            store,
            client,
            metrics,
        }
    }

    async fn endpoint(
        &self,
        provider_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<CompatibleEndpoint, ProxyError> {
        let _timer = self.metrics.time_stage(Stage::CredentialRead);
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            endpoint = self.store.compatible_endpoint(provider_id) => endpoint,
        }
    }

    async fn send(
        &self,
        endpoint: &CompatibleEndpoint,
        path: &str,
        body: Value,
        cancellation: &CancellationToken,
    ) -> Result<Response, ProxyError> {
        let upstream = self
            .client
            .post(format!("{}/{path}", endpoint.base_url))
            .bearer_auth(&endpoint.api_key)
            .json(&body);
        drop(body);
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            response = upstream.send() => response
                .map_err(|_| ProxyError::new(ErrorKind::Upstream, format!("{NAME} request failed")))?,
        };
        // OpenRouter answers 403 when moderation flags one request, so it does not reject the key.
        if response.status() == StatusCode::FORBIDDEN {
            return Err(rejection(
                response,
                ErrorKind::InvalidRequest,
                format!("{NAME} rejected the request"),
            )
            .await);
        }
        check_api_response(response, NAME).await
    }
}

#[async_trait]
impl Provider for OpenAiCompatibleProvider {
    async fn generate_image(
        &self,
        provider_id: &str,
        mut request: ImageRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let endpoint = self.endpoint(provider_id, &cancellation).await?;
        let images = std::mem::take(&mut request.images);
        let mut body = openai::image_body(request);
        body["response_format"] = json!("b64_json");
        if !images.is_empty() {
            // OpenRouter edits through the generation endpoint.
            body["input_references"] = images.into_iter().map(image_part).collect();
        }
        let response = self
            .send(&endpoint, "images/generations", body, &cancellation)
            .await?;
        Ok(openai::image_stream(response))
    }

    async fn infer(
        &self,
        provider_id: &str,
        request: InferenceRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let endpoint = self.endpoint(provider_id, &cancellation).await?;
        let (path, body) = match endpoint.api {
            UpstreamApi::ChatCompletions => ("chat/completions", chat_body(request)),
            UpstreamApi::Responses => ("responses", responses_body(request)),
        };
        let response = self.send(&endpoint, path, body, &cancellation).await?;
        Ok(match endpoint.api {
            UpstreamApi::ChatCompletions => chat_stream(response, cancellation),
            UpstreamApi::Responses => openai::responses_stream(response, None, cancellation),
        })
    }
}

fn image_part(url: String) -> Value {
    let mut value = json!({"type":"image_url","image_url":{}});
    value["image_url"]["url"] = Value::String(url);
    value
}

fn responses_body(mut request: InferenceRequest) -> Value {
    let cache_control = request.cache_control.take();
    let mut body = openai::responses_body(request, true);
    if let Some(cache_control) = cache_control {
        body["cache_control"] = cache_control;
    }
    // OpenRouter requires these fields on replayed output items; OpenAI treats them as optional.
    for (index, item) in body["input"]
        .as_array_mut()
        .expect("request input is an array")
        .iter_mut()
        .enumerate()
    {
        if item["type"] == "function_call" {
            item["id"] = json!(format!("fc_{index}"));
        } else if item["role"] == "assistant" {
            item["id"] = json!(format!("msg_{index}"));
            item["status"] = json!("completed");
        }
    }
    body
}

fn chat_content(mut content: Vec<ContentPart>) -> Value {
    // Text-only servers accept plain strings but not content arrays.
    if let [
        ContentPart {
            content: Content::Text(text),
            cache_control: None,
        },
    ] = content.as_mut_slice()
    {
        return Value::String(std::mem::take(text));
    }
    content
        .into_iter()
        .map(|part| {
            let mut value = match part.content {
                Content::Text(text) => {
                    let mut value = json!({"type":"text"});
                    value["text"] = Value::String(text);
                    value
                }
                Content::Image(url) => image_part(url),
            };
            if let Some(cache_control) = part.cache_control {
                value["cache_control"] = cache_control;
            }
            value
        })
        .collect()
}

fn chat_body(request: InferenceRequest) -> Value {
    let messages = request
        .messages
        .into_iter()
        .map(|message| {
            let role = match message.role {
                // Many compatible servers know only the original system role.
                Role::System | Role::Developer => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };
            let mut value = json!({"role":role});
            value["content"] = if message.content.is_empty() && !message.tool_calls.is_empty() {
                Value::Null
            } else {
                chat_content(message.content)
            };
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = message
                    .tool_calls
                    .into_iter()
                    .map(|call| json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}}))
                    .collect();
            }
            if let Some(id) = message.tool_call_id {
                value["tool_call_id"] = Value::String(id);
            }
            value
        })
        .collect();
    let mut body =
        json!({"model":request.model,"stream":true,"stream_options":{"include_usage":true}});
    body["messages"] = messages;
    if let Some(limit) = request.max_output_tokens {
        body["max_tokens"] = json!(limit);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(top_p) = request.top_p {
        body["top_p"] = json!(top_p);
    }
    if !request.stop.is_empty() {
        body["stop"] = json!(request.stop);
    }
    if let Some(cache_control) = request.cache_control {
        body["cache_control"] = cache_control;
    }
    if let Some(key) = request.prompt_cache_key {
        body["prompt_cache_key"] = Value::String(key);
    }
    let mut tools = Vec::new();
    for tool in request.tools {
        match tool {
            Tool::WebSearch => body["web_search_options"] = json!({}),
            // Chat Completions has no hosted interpreter.
            Tool::CodeInterpreter => {}
            Tool::Function(function) => {
                let mut definition = json!({"name":function.name});
                definition["parameters"] = function.parameters;
                if let Some(description) = function.description {
                    definition["description"] = Value::String(description);
                }
                if let Some(strict) = function.strict {
                    definition["strict"] = Value::Bool(strict);
                }
                let mut tool = json!({"type":"function"});
                tool["function"] = definition;
                tools.push(tool);
            }
        }
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        match request.tool_choice {
            ToolChoice::Auto => {}
            ToolChoice::None => body["tool_choice"] = json!("none"),
            ToolChoice::Required => body["tool_choice"] = json!("required"),
            ToolChoice::Function(name) => {
                body["tool_choice"] = json!({"type":"function","function":{"name":name}});
            }
        }
    }
    body
}

#[derive(Deserialize)]
struct Chunk {
    error: Option<Value>,
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<ChunkUsage>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct Delta {
    content: Option<String>,
    tool_calls: Option<Vec<CallDelta>>,
    annotations: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct CallDelta {
    index: usize,
    id: Option<String>,
    #[serde(default)]
    function: FunctionDelta,
}

#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct ChunkUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptDetails>,
    /// OpenRouter reports the charged amount.
    cost: Option<f64>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<u64>,
}

fn chat_stream(response: Response, cancellation: CancellationToken) -> EventStream {
    let failed = |message: &str| ProxyError::new(ErrorKind::Upstream, format!("{NAME} {message}"));
    Box::pin(async_stream::try_stream! {
        let mut lines = FramedRead::new(
            StreamReader::new(response.bytes_stream().map_err(std::io::Error::other)),
            LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
        );
        let mut finish_reason = None;
        // Whether each started call has received arguments.
        let mut calls = HashMap::<usize, bool>::new();
        // Usage can follow the finish reason, so the stream is read to its end.
        loop {
            let line = tokio::select! {
                _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
                line = lines.next() => match line {
                    Some(Ok(line)) => Ok(Some(line)),
                    Some(Err(LinesCodecError::MaxLineLengthExceeded)) => Err(failed("stream event too large")),
                    Some(Err(_)) => Err(failed("stream failed")),
                    None => Ok(None),
                },
            }?;
            let Some(line) = line else { break };
            let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
            if data == "[DONE]" { break; }
            let chunk: Chunk = serde_json::from_str(data).map_err(|_| failed("sent a malformed stream event"))?;
            if let Some(usage) = chunk.usage {
                yield ProviderEvent::Usage(Usage {
                    input_tokens: usage.prompt_tokens,
                    cached_tokens: usage.prompt_tokens_details.and_then(|details| details.cached_tokens).unwrap_or(0),
                    output_tokens: usage.completion_tokens,
                    cost_usd: usage.cost,
                });
            }
            if chunk.error.is_some() { Err(failed("generation failed"))?; }
            let Some(choice) = chunk.choices.into_iter().next() else { continue };
            if let Some(content) = choice.delta.content.filter(|content| !content.is_empty()) {
                yield ProviderEvent::TextDelta(content);
            }
            for call in choice.delta.tool_calls.unwrap_or_default() {
                let arguments = call.function.arguments.unwrap_or_default();
                let started = calls.contains_key(&call.index);
                *calls.entry(call.index).or_default() |= !arguments.is_empty();
                // Some servers repeat the ID and name, or blank them, after the first delta.
                yield ProviderEvent::ToolCallDelta {
                    index: call.index,
                    id: call.id.filter(|_| !started),
                    name: call.function.name.filter(|_| !started),
                    arguments,
                };
            }
            for mut annotation in choice.delta.annotations.unwrap_or_default() {
                let citation = &mut annotation["url_citation"];
                if let (Value::String(url), Some(start), Some(end)) =
                    (citation["url"].take(), citation["start_index"].as_u64(), citation["end_index"].as_u64())
                {
                    yield ProviderEvent::Citation {
                        url,
                        title: citation["title"].as_str().unwrap_or_default().to_owned(),
                        start_index: start as usize,
                        end_index: end as usize,
                    };
                }
            }
            finish_reason = choice.finish_reason.or(finish_reason);
        }
        let finish = match finish_reason.as_deref() {
            None => Err(failed("stream ended without a finish reason"))?,
            Some("error" | "content_filter") => Err(failed("generation failed or was filtered"))?,
            Some("length") => FinishReason::Length,
            // Some servers report "stop" after function calls.
            Some(_) if !calls.is_empty() => FinishReason::ToolCalls,
            Some(_) => FinishReason::Stop,
        };
        if matches!(finish, FinishReason::ToolCalls) {
            // A call without parameters can arrive with empty arguments, which are not valid JSON.
            for (index, _) in calls.into_iter().filter(|(_, arguments)| !arguments) {
                yield ProviderEvent::ToolCallDelta { index, id: None, name: None, arguments: "{}".into() };
            }
        }
        yield ProviderEvent::Finished(finish);
    })
}
