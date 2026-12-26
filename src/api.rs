use std::{sync::Arc, time::Instant};

mod output;
use output::{chat_stream, collect, image, responses_stream};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    core::{
        Content, ContentPart, ErrorKind, FunctionDefinition, ImageRequest, InferenceRequest,
        Message, Principal, ProxyError, Role, Tool, ToolCall, ToolChoice,
    },
    gateway::Gateway,
    metrics::{Metrics, Stage},
    store::PgStore,
};

// Requests can carry inline base64 images.
const INFERENCE_BODY_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct ApiState {
    pub gateway: Arc<Gateway>,
    pub store: PgStore,
    pub metrics: Arc<Metrics>,
}

pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/responses", post(responses))
        .route(
            "/v1/images/generations",
            post(|state, headers, body| images(state, headers, body, false)),
        )
        .route(
            "/v1/images/edits",
            post(|state, headers, body| images(state, headers, body, true)),
        )
        .layer(DefaultBodyLimit::max(INFERENCE_BODY_LIMIT))
        .with_state(state)
}

async fn metrics(State(state): State<ApiState>) -> Response {
    match state.metrics.render() {
        Ok(body) => (
            [(
                "content-type",
                "application/openmetrics-text; version=1.0.0; charset=utf-8",
            )],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        self.api_response(None)
    }
}

impl ProxyError {
    fn api_response(self, identity: Option<(uuid::Uuid, uuid::Uuid)>) -> Response {
        let status = match self.kind {
            ErrorKind::InvalidRequest => StatusCode::BAD_REQUEST,
            ErrorKind::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorKind::NotFound => StatusCode::NOT_FOUND,
            ErrorKind::Conflict => StatusCode::CONFLICT,
            ErrorKind::ModelNotFound => StatusCode::NOT_FOUND,
            ErrorKind::QuotaExceeded => StatusCode::TOO_MANY_REQUESTS,
            ErrorKind::Unavailable | ErrorKind::Persistence => StatusCode::SERVICE_UNAVAILABLE,
            ErrorKind::Timeout => StatusCode::GATEWAY_TIMEOUT,
            ErrorKind::Upstream
            | ErrorKind::UpstreamAuth
            | ErrorKind::CredentialsRejected
            | ErrorKind::Cancelled => StatusCode::BAD_GATEWAY,
        };
        let body = json!({"error": {"message": self.message, "type": self.kind.as_str(), "code": self.kind.as_str(), "param": null}});
        match identity {
            Some((request_id, account_id)) => {
                tracing::warn!(event = "api_error", %request_id, %account_id, error_kind = self.kind.as_str(), body_json = %body)
            }
            None => {
                tracing::warn!(event = "api_error", error_kind = self.kind.as_str(), body_json = %body)
            }
        }
        (status, Json(body)).into_response()
    }
}

#[derive(Deserialize)]
struct WireMessage {
    role: String,
    tool_calls: Option<Vec<WireToolCall>>,
    tool_call_id: Option<String>,
}

#[derive(Deserialize)]
struct WireToolCall {
    id: String,
    r#type: String,
    function: WireCallFunction,
}

#[derive(Deserialize)]
struct WireCallFunction {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    description: Option<String>,
    parameters: Value,
    strict: Option<bool>,
}

#[derive(Deserialize)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Deserialize)]
struct ChatRequest {
    model: String,
    #[serde(default)]
    stream: bool,
    stream_options: Option<StreamOptions>,
    max_tokens: Option<u32>,
    max_completion_tokens: Option<u32>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    stop: Option<Value>,
    tools: Option<Vec<Value>>,
    tool_choice: Option<Value>,
    web_search_options: Option<Value>,
    cache_control: Option<Value>,
    prompt_cache_key: Option<String>,
}

#[derive(Deserialize)]
struct ResponsesRequest {
    model: String,
    instructions: Option<String>,
    #[serde(default)]
    stream: bool,
    max_output_tokens: Option<u32>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    tools: Option<Vec<Value>>,
    tool_choice: Option<Value>,
    cache_control: Option<Value>,
    prompt_cache_key: Option<String>,
}

#[derive(Deserialize)]
struct ImagesRequest {
    model: String,
    prompt: String,
    size: Option<String>,
    quality: Option<String>,
    background: Option<String>,
}

#[derive(Deserialize)]
struct ImageReference {
    image_url: String,
}

fn invalid(message: &str) -> ProxyError {
    ProxyError::new(ErrorKind::InvalidRequest, message)
}

fn message(item: &mut Value, responses: bool) -> Result<Message, ProxyError> {
    let message = WireMessage::deserialize(&*item).map_err(|_| invalid("Invalid message"))?;
    let role = match message.role.as_str() {
        "system" => Role::System,
        "developer" => Role::Developer,
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" if !responses => Role::Tool,
        _ => return Err(invalid("Unsupported message role")),
    };
    let mut tool_calls = Vec::new();
    for call in message.tool_calls.unwrap_or_default() {
        if responses || !matches!(role, Role::Assistant) || call.r#type != "function" {
            return Err(invalid("Only assistant function tool calls are supported"));
        }
        validate_call(&call.id, &call.function.name, &call.function.arguments)?;
        tool_calls.push(ToolCall {
            id: call.id,
            name: call.function.name,
            arguments: call.function.arguments,
        });
    }
    if matches!(role, Role::Tool) != message.tool_call_id.is_some() {
        return Err(invalid("tool_call_id is required only for tool messages"));
    }
    let content = match item.get_mut("content") {
        None | Some(Value::Null) if !tool_calls.is_empty() => Vec::new(),
        Some(value) => content(value, &role, responses)?,
        None => return Err(invalid("Message content is required")),
    };
    Ok(Message {
        role,
        content,
        tool_calls,
        tool_call_id: message.tool_call_id,
    })
}

fn content(
    value: &mut Value,
    role: &Role,
    responses: bool,
) -> Result<Vec<ContentPart>, ProxyError> {
    let parts = match value {
        Value::String(text) => {
            return Ok(vec![ContentPart {
                content: Content::Text(text.clone()),
                cache_control: None,
            }]);
        }
        Value::Array(parts) => parts,
        _ => return Err(invalid("Expected text or a content array")),
    };
    let mut content = Vec::with_capacity(parts.len());
    for part in parts {
        // Cloned rather than taken so the logged request body keeps the marker.
        let cache_control = part
            .get("cache_control")
            .filter(|marker| !marker.is_null())
            .cloned();
        let url = match (responses, role, part["type"].as_str()) {
            (false, _, Some("text"))
            | (true, _, Some("input_text"))
            | (true, Role::Assistant, Some("output_text")) => {
                let text = part["text"]
                    .as_str()
                    .ok_or_else(|| invalid("Expected text content"))?;
                content.push(ContentPart {
                    content: Content::Text(text.to_owned()),
                    cache_control,
                });
                continue;
            }
            (false, Role::User, Some("image_url")) => part
                .get_mut("image_url")
                .and_then(|image| image.get_mut("url")),
            (true, _, Some("input_image")) if part["file_id"].is_null() => {
                part.get_mut("image_url")
            }
            _ => return Err(invalid("Unsupported content part")),
        };
        let Some(Value::String(url)) = url else {
            return Err(invalid("Expected an image URL"));
        };
        if !url.starts_with("https://")
            && !url
                .strip_prefix("data:image/")
                .and_then(|url| url.split_once(";base64,"))
                .is_some_and(|(format, data)| !format.is_empty() && !data.is_empty())
        {
            return Err(invalid("Expected an HTTPS or base64 image data URL"));
        }
        content.push(ContentPart {
            content: Content::Image(std::mem::take(url)),
            cache_control,
        });
    }
    Ok(content)
}

// Ignored fields can also contain image references, for example an edit mask.
fn redact_images(value: &mut Value) -> &Value {
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                if matches!(key.as_str(), "image_url" | "b64_json") {
                    *field = Value::String("[image]".into());
                } else {
                    redact_images(field);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_images(item);
            }
        }
        Value::String(text) if text.starts_with("data:image/") => *text = "[image]".into(),
        _ => {}
    }
    value
}

fn validate(request: &InferenceRequest) -> Result<(), ProxyError> {
    if request.model.trim().is_empty() {
        return Err(invalid("model must not be empty"));
    }
    if request.max_output_tokens == Some(0) {
        return Err(invalid("Output token limit must be positive"));
    }
    if request
        .temperature
        .is_some_and(|value| !(0.0..=2.0).contains(&value))
    {
        return Err(invalid("temperature must be between 0 and 2"));
    }
    if request
        .top_p
        .is_some_and(|value| !(0.0..=1.0).contains(&value))
    {
        return Err(invalid("top_p must be between 0 and 1"));
    }
    let mut pending = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    for message in &request.messages {
        for call in &message.tool_calls {
            if !seen.insert(call.id.as_str()) {
                return Err(invalid("Duplicate tool call ID"));
            }
            pending.insert(call.id.as_str());
        }
        if let Some(id) = &message.tool_call_id
            && !pending.remove(id.as_str())
        {
            return Err(invalid(
                "Tool result must reference an earlier unanswered tool call",
            ));
        }
    }
    Ok(())
}

fn validate_call(id: &str, name: &str, arguments: &str) -> Result<(), ProxyError> {
    if id.is_empty()
        || name.is_empty()
        || !serde_json::from_str::<Value>(arguments).is_ok_and(|value| value.is_object())
    {
        return Err(invalid("Invalid function call"));
    }
    Ok(())
}

fn tools(
    values: Vec<Value>,
    choice: Option<Value>,
    responses: bool,
    web_search: Option<Value>,
) -> Result<(Vec<Tool>, ToolChoice), ProxyError> {
    let mut tools = Vec::new();
    let mut names = std::collections::HashSet::new();
    for mut value in values {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Tool type is required"))?;
        match kind {
            "function" => {
                let function = if responses {
                    value
                } else {
                    value
                        .as_object_mut()
                        .expect("tool has a type field")
                        .remove("function")
                        .ok_or_else(|| invalid("Function definition is required"))?
                };
                let function: WireFunction = serde_json::from_value(function)
                    .map_err(|_| invalid("Invalid function definition"))?;
                if function.name.is_empty()
                    || function.name.len() > 64
                    || !function
                        .name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
                    || !function.parameters.is_object()
                    || !names.insert(function.name.clone())
                {
                    return Err(invalid("Invalid or duplicate function definition"));
                }
                tools.push(Tool::Function(FunctionDefinition {
                    name: function.name,
                    description: function.description,
                    parameters: function.parameters,
                    strict: function.strict,
                }));
            }
            "web_search" | "web_search_preview"
                if responses && !tools.iter().any(|tool| matches!(tool, Tool::WebSearch)) =>
            {
                tools.push(Tool::WebSearch);
            }
            "code_interpreter"
                if responses
                    && !tools
                        .iter()
                        .any(|tool| matches!(tool, Tool::CodeInterpreter)) =>
            {
                tools.push(Tool::CodeInterpreter);
            }
            _ => {}
        }
    }
    if let Some(options) = web_search {
        if !options.is_object() {
            return Err(invalid("web_search_options must be an object"));
        }
        tools.push(Tool::WebSearch);
    }
    let choice = match choice {
        None => ToolChoice::Auto,
        Some(Value::String(value)) => match value.as_str() {
            "none" => ToolChoice::None,
            "required" if !tools.is_empty() => ToolChoice::Required,
            _ => ToolChoice::Auto,
        },
        Some(value) => {
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("tool_choice requires a type"))?;
            if kind != "function" {
                return Ok((tools, ToolChoice::Auto));
            }
            let function = if responses {
                &value
            } else {
                &value["function"]
            };
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("Function tool_choice requires a name"))?;
            if !names.contains(name) {
                return Err(invalid("tool_choice references an undefined function"));
            }
            ToolChoice::Function(name.to_owned())
        }
    };
    Ok((tools, choice))
}

async fn authenticate(state: &ApiState, headers: &HeaderMap) -> Result<Principal, ProxyError> {
    let _timer = state.metrics.time_stage(Stage::Authentication);
    let token = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.is_empty())
        .map(|(_, token)| token)
        .ok_or_else(|| ProxyError::new(ErrorKind::Unauthorized, "A bearer token is required"))?;
    let digest = Sha256::digest(token.as_bytes());
    state
        .store
        .authenticate_token(&digest)
        .await?
        .ok_or_else(|| ProxyError::new(ErrorKind::Unauthorized, "Invalid or revoked API token"))
}

async fn models(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ProxyError> {
    let principal = authenticate(&state, &headers).await?;
    let models = state.store.routed_models(principal.account_id).await?;
    // Routes carry no creation time or owner; clients that type the list require both fields.
    let data: Vec<_> = models
        .iter()
        .map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "llmproxy"}))
        .collect();
    Ok(Json(json!({"object": "list", "data": data})))
}

async fn chat(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ProxyError> {
    let started = Instant::now();
    let principal = authenticate(&state, &headers).await?;
    let account_id = principal.account_id;
    let token_id = principal.token_id;
    let (stream, mut request_body, model, streaming, include_usage) = async {
        let Json(mut request_body) =
            body.map_err(|_| invalid("Invalid Chat Completions JSON request"))?;
        let body = ChatRequest::deserialize(&request_body)
            .map_err(|_| invalid("Invalid Chat Completions request"))?;
        let messages = request_body
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .filter(|messages| !messages.is_empty())
            .ok_or_else(|| invalid("At least one message is required"))?;
        let stop = match body.stop {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(text)) if !text.is_empty() => vec![text],
            Some(Value::Array(values)) if !values.is_empty() && values.len() <= 4 => values
                .into_iter()
                .map(|value| match value {
                    Value::String(text) if !text.is_empty() => Ok(text),
                    _ => Err(invalid("Invalid stop sequence")),
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(invalid("stop must contain one to four nonempty strings")),
        };
        let (tools, tool_choice) = tools(
            body.tools.unwrap_or_default(),
            body.tool_choice,
            false,
            body.web_search_options,
        )?;
        let request = InferenceRequest {
            tools,
            tool_choice,
            model: body.model.clone(),
            messages: messages
                .iter_mut()
                .map(|item| message(item, false))
                .collect::<Result<_, _>>()?,
            max_output_tokens: body.max_completion_tokens.or(body.max_tokens),
            temperature: body.temperature,
            top_p: body.top_p,
            stop,
            cache_control: body.cache_control,
            prompt_cache_key: body.prompt_cache_key,
        };
        validate(&request)?;
        let stream = state.gateway.execute(principal, request, started).await?;
        Ok::<_, ProxyError>((
            stream,
            request_body,
            body.model,
            body.stream,
            body.stream_options
                .is_some_and(|options| options.include_usage),
        ))
    }
    .await
    .inspect_err(|error| state.metrics.rejected(token_id, error.kind))?;
    let request_id = stream.request_id;
    tracing::info!(event = "api_request", %request_id, %account_id, body_json = %redact_images(&mut request_body));
    let result = if streaming {
        chat_stream(stream, account_id, model, include_usage).await
    } else {
        collect(stream, account_id, model, false).await
    };
    Ok(result.unwrap_or_else(|error| error.api_response(Some((request_id, account_id)))))
}

async fn responses(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ProxyError> {
    let started = Instant::now();
    let principal = authenticate(&state, &headers).await?;
    let account_id = principal.account_id;
    let token_id = principal.token_id;
    let (stream, mut request_body, model, streaming) = async {
        let Json(mut request_body) = body.map_err(|_| invalid("Invalid Responses JSON request"))?;
        let body = ResponsesRequest::deserialize(&request_body)
            .map_err(|_| invalid("Invalid Responses request"))?;
        let mut input = match request_body.get_mut("input") {
            Some(Value::String(text)) => vec![Message {
                role: Role::User,
                content: vec![ContentPart {
                    content: Content::Text(text.clone()),
                    cache_control: None,
                }],
                tool_calls: Vec::new(),
                tool_call_id: None,
            }],
            Some(Value::Array(items)) => response_messages(items)?,
            _ => return Err(invalid("input must be text or an array of input items")),
        };
        if let Some(instructions) = body.instructions {
            input.insert(
                0,
                Message {
                    role: Role::System,
                    content: vec![ContentPart {
                        content: Content::Text(instructions),
                        cache_control: None,
                    }],
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                },
            );
        }
        let (tools, tool_choice) =
            tools(body.tools.unwrap_or_default(), body.tool_choice, true, None)?;
        let request = InferenceRequest {
            tools,
            tool_choice,
            model: body.model.clone(),
            messages: input,
            max_output_tokens: body.max_output_tokens,
            temperature: body.temperature,
            top_p: body.top_p,
            stop: Vec::new(),
            cache_control: body.cache_control,
            prompt_cache_key: body.prompt_cache_key,
        };
        validate(&request)?;
        let stream = state.gateway.execute(principal, request, started).await?;
        Ok::<_, ProxyError>((stream, request_body, body.model, body.stream))
    }
    .await
    .inspect_err(|error| state.metrics.rejected(token_id, error.kind))?;
    let request_id = stream.request_id;
    tracing::info!(event = "api_request", %request_id, %account_id, body_json = %redact_images(&mut request_body));
    let result = if streaming {
        responses_stream(stream, account_id, model).await
    } else {
        collect(stream, account_id, model, true).await
    };
    Ok(result.unwrap_or_else(|error| error.api_response(Some((request_id, account_id)))))
}

async fn images(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
    edit: bool,
) -> Result<Response, ProxyError> {
    let started = Instant::now();
    let principal = authenticate(&state, &headers).await?;
    let account_id = principal.account_id;
    let token_id = principal.token_id;
    let (stream, mut request_body, reference_images) = async {
        let Json(mut request_body) = body.map_err(|_| invalid("Invalid Images JSON request"))?;
        let mut images = Vec::new();
        let references = request_body
            .as_object_mut()
            .and_then(|body| body.remove("images"));
        if edit {
            let references = references.ok_or_else(|| invalid("images is required"))?;
            let references: Vec<ImageReference> =
                serde_json::from_value(references).map_err(|_| invalid("Invalid images"))?;
            if references.is_empty()
                || references
                    .iter()
                    .any(|image| image.image_url.trim().is_empty())
            {
                return Err(invalid("images must contain nonempty image URLs"));
            }
            images.extend(references.into_iter().map(|image| image.image_url));
        }
        let body = ImagesRequest::deserialize(&request_body)
            .map_err(|_| invalid("Invalid Images request"))?;
        if body.model.trim().is_empty() || body.prompt.trim().is_empty() {
            return Err(invalid("model and prompt must not be empty"));
        }
        let reference_images = images.len();
        let request = ImageRequest {
            model: body.model,
            prompt: body.prompt,
            images,
            size: body.size,
            quality: body.quality,
            background: body.background,
        };
        let stream = state
            .gateway
            .generate_image(principal, request, started)
            .await?;
        Ok::<_, ProxyError>((stream, request_body, reference_images))
    }
    .await
    .inspect_err(|error| state.metrics.rejected(token_id, error.kind))?;
    let request_id = stream.request_id;
    tracing::info!(event = "api_request", %request_id, %account_id, reference_images, body_json = %redact_images(&mut request_body));
    Ok(image(stream, account_id)
        .await
        .unwrap_or_else(|error| error.api_response(Some((request_id, account_id)))))
}

#[derive(Deserialize)]
struct InputCall {
    call_id: String,
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct InputResult {
    call_id: String,
}

#[derive(Deserialize)]
struct ServerToolHistory {
    id: String,
    status: String,
}

fn response_messages(items: &mut [Value]) -> Result<Vec<Message>, ProxyError> {
    if items.is_empty() {
        return Err(invalid("At least one input item is required"));
    }
    let mut result = Vec::new();
    for item in items {
        let kind = match item.get("type") {
            None => "message",
            Some(value) => value
                .as_str()
                .ok_or_else(|| invalid("Invalid input item type"))?,
        };
        match kind {
            "web_search_call" | "code_interpreter_call" => {
                let call = ServerToolHistory::deserialize(&*item)
                    .map_err(|_| invalid("Unsupported hosted tool history item"))?;
                if call.id.is_empty() || !matches!(call.status.as_str(), "completed" | "failed") {
                    return Err(invalid("Only finished hosted tool history is supported"));
                }
                // Finished hosted tool calls are informational; the following assistant text is the result.
            }
            "function_call" => {
                let call = InputCall::deserialize(&*item)
                    .map_err(|_| invalid("Invalid function_call item"))?;
                validate_call(&call.call_id, &call.name, &call.arguments)?;
                result.push(Message {
                    role: Role::Assistant,
                    content: Vec::new(),
                    tool_calls: vec![ToolCall {
                        id: call.call_id,
                        name: call.name,
                        arguments: call.arguments,
                    }],
                    tool_call_id: None,
                });
            }
            "function_call_output" => {
                let output = InputResult::deserialize(&*item)
                    .map_err(|_| invalid("Invalid function_call_output item"))?;
                result.push(Message {
                    role: Role::Tool,
                    content: content(&mut item["output"], &Role::Tool, true)?,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(output.call_id),
                });
            }
            "message" => result.push(message(item, true)?),
            _ => return Err(invalid("Unsupported input item")),
        }
    }
    if result.is_empty() {
        return Err(invalid("At least one message or function item is required"));
    }
    Ok(result)
}
