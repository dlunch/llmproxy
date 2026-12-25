use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use tokio_util::sync::CancellationToken;

#[derive(sqlx::FromRow)]
pub struct Principal {
    pub account_id: uuid::Uuid,
    pub token_id: uuid::Uuid,
}

pub struct AccountUsage {
    pub account_id: uuid::Uuid,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(
    Debug, Clone, Copy, Hash, PartialEq, Eq, serde::Deserialize, serde::Serialize, sqlx::Type,
)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum ProviderKind {
    Codex,
    Claude,
    Anthropic,
    OpenAi,
    #[serde(rename = "openai_compatible")]
    #[sqlx(rename = "openai_compatible")]
    OpenAiCompatible,
}

impl ProviderKind {
    pub fn uses_api_key(self) -> bool {
        matches!(
            self,
            Self::Anthropic | Self::OpenAi | Self::OpenAiCompatible
        )
    }
}

/// The protocol an OpenAI-compatible upstream serves.
#[derive(Clone, Copy, serde::Deserialize, serde::Serialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum UpstreamApi {
    ChatCompletions,
    Responses,
}

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum RoutingStrategy {
    LeastUsed,
    Priority,
}

pub struct RoutingContext {
    pub usage: AccountUsage,
    pub strategy: RoutingStrategy,
}

#[derive(Clone)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentPart>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
}

#[derive(Clone)]
pub struct ContentPart {
    pub content: Content,
    /// Client-supplied prompt cache breakpoint, forwarded verbatim to providers that support it.
    pub cache_control: Option<serde_json::Value>,
}

#[derive(Clone)]
pub enum Content {
    Text(String),
    Image(String),
}

#[derive(Clone)]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Clone)]
pub struct InferenceRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
    pub tools: Vec<Tool>,
    pub tool_choice: ToolChoice,
    /// Client-supplied automatic prompt caching, forwarded verbatim to providers that support it.
    pub cache_control: Option<serde_json::Value>,
    pub prompt_cache_key: Option<String>,
}

#[derive(Clone)]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    /// Reference image URLs; a request with references edits them instead of generating.
    pub images: Vec<String>,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub background: Option<String>,
}

#[derive(Clone)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: Option<String>,
    pub parameters: serde_json::Value,
    pub strict: Option<bool>,
}

#[derive(Clone)]
pub enum Tool {
    Function(FunctionDefinition),
    /// Web search that can also open the pages it finds, like OpenAI's tool.
    WebSearch,
    CodeInterpreter,
}

#[derive(Clone)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Function(String),
}

#[derive(Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub enum ServerToolStatus {
    InProgress,
    /// Searching or interpreting, depending on the tool.
    Running,
    Completed,
    Failed,
}

#[derive(Clone)]
pub enum WebAction {
    Search { query: String },
    OpenPage { url: String },
    FindInPage { url: String, pattern: String },
}

/// A provider-hosted tool call; details are `None` until the provider reports them.
#[derive(Clone)]
pub enum ServerToolCall {
    WebSearch(Option<WebAction>),
    CodeInterpreter { code: Option<String> },
}

#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub input_tokens: u64,
    /// Cache-read input tokens, already counted in `input_tokens`.
    pub cached_tokens: u64,
    pub output_tokens: u64,
    /// Cost reported by the provider itself.
    pub cost_usd: Option<f64>,
}

pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
}

pub enum ProviderEvent {
    TextDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    ServerTool {
        id: String,
        call: ServerToolCall,
        status: ServerToolStatus,
    },
    Citation {
        url: String,
        title: String,
        start_index: usize,
        end_index: usize,
    },
    /// Base64-encoded image data.
    Image(String),
    Usage(Usage),
    Finished(FinishReason),
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProxyError>> + Send>>;

#[async_trait]
pub trait Provider: Send + Sync {
    async fn infer(
        &self,
        provider_id: &str,
        request: InferenceRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError>;

    async fn generate_image(
        &self,
        _provider_id: &str,
        _request: ImageRequest,
        _cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Provider does not support image generation",
        ))
    }

    async fn refresh_credentials(&self, _provider_id: &str) -> Result<(), ProxyError> {
        Ok(())
    }

    async fn shutdown(&self) {}
}

#[derive(Debug, Clone, Copy)]
pub enum ErrorKind {
    InvalidRequest,
    Unauthorized,
    NotFound,
    Conflict,
    ModelNotFound,
    QuotaExceeded,
    Unavailable,
    UpstreamAuth,
    /// Upstream refused the stored credentials, so the provider needs a new login.
    CredentialsRejected,
    Upstream,
    Timeout,
    Cancelled,
    Persistence,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Unauthorized => "unauthorized",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::ModelNotFound => "model_not_found",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Unavailable => "unavailable",
            Self::UpstreamAuth => "upstream_auth",
            Self::CredentialsRejected => "credentials_rejected",
            Self::Upstream => "upstream",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Persistence => "persistence",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProxyError {
    pub kind: ErrorKind,
    pub message: String,
    pub upstream: Option<UpstreamRejection>,
}

/// The upstream's own answer, which is logged but not sent to the client.
#[derive(Debug)]
pub struct UpstreamRejection {
    pub status: u16,
    pub body: String,
}

impl ProxyError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            upstream: None,
        }
    }
}

pub struct Route {
    pub model: String,
    pub provider_id: String,
    pub provider_kind: ProviderKind,
    pub provider_label: String,
    pub upstream_model: String,
    pub priority: i32,
}
