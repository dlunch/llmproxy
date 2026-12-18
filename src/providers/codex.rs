use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode, header::HeaderMap};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{auth_json, credentials_need_refresh};

use crate::{
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, ImageRequest, InferenceRequest,
        Provider, ProviderEvent, ProviderKind, ProxyError, Role, ServerToolCall, ServerToolStatus,
        Tool, ToolChoice, Usage, WebAction,
    },
    metrics::{Metrics, Stage},
    store::{PgStore, ProviderCredentials, QuotaWindow},
};

// Protocol follows openai/codex 091008729d5572712ac08964a9602eb71cf31428, codex-rs/login/src.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct CodexAuth {
    client: Client,
    issuer: String,
}

pub struct DeviceLogin {
    pub verification_url: String,
    pub user_code: String,
    pub device_auth_id: String,
    pub interval_seconds: i64,
    pub expires_at: DateTime<Utc>,
}

pub enum LoginPoll {
    Pending,
    Complete(ProviderCredentials),
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
}

impl CodexAuth {
    pub fn new(client: Client, issuer: String) -> Self {
        Self {
            client,
            issuer: issuer.trim_end_matches('/').to_owned(),
        }
    }

    pub async fn start_device_login(&self) -> Result<DeviceLogin, ProxyError> {
        let response = self
            .client
            .post(format!("{}/api/accounts/deviceauth/usercode", self.issuer))
            .timeout(Duration::from_secs(30))
            .json(&json!({"client_id": CLIENT_ID}))
            .send()
            .await
            .map_err(|_| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Codex login service unavailable")
            })?;
        let body = auth_json(response).await?;
        let device_auth_id = body["device_auth_id"]
            .as_str()
            .ok_or_else(|| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex login response")
            })?
            .to_owned();
        let user_code = body
            .get("user_code")
            .or_else(|| body.get("usercode"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex login response")
            })?
            .to_owned();
        let interval = body["interval"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|seconds| (1..=900).contains(seconds))
            .ok_or_else(|| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex polling interval")
            })?;
        Ok(DeviceLogin {
            verification_url: format!("{}/codex/device", self.issuer),
            user_code,
            device_auth_id,
            interval_seconds: interval,
            expires_at: Utc::now() + chrono::Duration::minutes(15),
        })
    }

    pub async fn poll_device_login(
        &self,
        device_auth_id: &str,
        user_code: &str,
    ) -> Result<LoginPoll, ProxyError> {
        let response = self
            .client
            .post(format!("{}/api/accounts/deviceauth/token", self.issuer))
            .timeout(Duration::from_secs(30))
            .json(&json!({"device_auth_id": device_auth_id, "user_code": user_code}))
            .send()
            .await
            .map_err(|_| ProxyError::new(ErrorKind::UpstreamAuth, "Codex login polling failed"))?;
        if matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ) {
            return Ok(LoginPoll::Pending);
        }
        let body = auth_json(response).await?;
        let code = body["authorization_code"].as_str().ok_or_else(|| {
            ProxyError::new(
                ErrorKind::UpstreamAuth,
                "Invalid Codex authorization response",
            )
        })?;
        let verifier = body["code_verifier"].as_str().ok_or_else(|| {
            ProxyError::new(
                ErrorKind::UpstreamAuth,
                "Invalid Codex authorization response",
            )
        })?;
        let redirect = format!("{}/deviceauth/callback", self.issuer);
        let response = self
            .client
            .post(format!("{}/oauth/token", self.issuer))
            .timeout(Duration::from_secs(30))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("code", code),
                ("code_verifier", verifier),
                ("redirect_uri", redirect.as_str()),
            ])
            .send()
            .await
            .map_err(|_| ProxyError::new(ErrorKind::UpstreamAuth, "Codex token exchange failed"))?;
        let tokens: TokenResponse =
            serde_json::from_value(auth_json(response).await?).map_err(|_| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex token response")
            })?;
        Ok(LoginPoll::Complete(tokens.credentials(None)?))
    }

    pub async fn refresh(
        &self,
        credentials: &ProviderCredentials,
    ) -> Result<ProviderCredentials, ProxyError> {
        let response = self
            .client
            .post(format!("{}/oauth/token", self.issuer))
            .timeout(Duration::from_secs(30))
            .json(&json!({"grant_type":"refresh_token", "client_id":CLIENT_ID,
                "refresh_token":credentials.refresh_token, "refresh_reason":"proactive_expiry"}))
            .send()
            .await
            .map_err(|_| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Codex credential refresh failed")
            })?;
        if matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Err(ProxyError::new(
                ErrorKind::CredentialsRejected,
                "Codex refresh token rejected",
            ));
        }
        let tokens: TokenResponse =
            serde_json::from_value(auth_json(response).await?).map_err(|_| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex token response")
            })?;
        tokens.credentials(Some(credentials))
    }
}

impl TokenResponse {
    fn credentials(
        self,
        previous: Option<&ProviderCredentials>,
    ) -> Result<ProviderCredentials, ProxyError> {
        let id_claims = self.id_token.as_deref().map(jwt_claims).transpose()?;
        let account_id = id_claims
            .as_ref()
            .and_then(|claims| claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str())
            .or_else(|| previous.and_then(|p| p.account_id.as_deref()))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Codex account identifier missing")
            })?
            .to_owned();
        if previous.is_some_and(|p| p.account_id.as_ref() != Some(&account_id)) {
            return Err(ProxyError::new(
                ErrorKind::UpstreamAuth,
                "Codex account changed during refresh",
            ));
        }
        if self.access_token.is_empty() {
            return Err(ProxyError::new(
                ErrorKind::UpstreamAuth,
                "Codex access token missing",
            ));
        }
        let expires_at = self
            .expires_in
            .and_then(|seconds| i64::try_from(seconds).ok())
            .and_then(chrono::Duration::try_seconds)
            .and_then(|duration| Utc::now().checked_add_signed(duration))
            .or_else(|| {
                jwt_claims(&self.access_token)
                    .ok()
                    .and_then(|claims| claims["exp"].as_i64())
                    .and_then(|exp| DateTime::from_timestamp(exp, 0))
            });
        let refresh_token = self
            .refresh_token
            .or_else(|| previous.and_then(|p| p.refresh_token.clone()))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ProxyError::new(ErrorKind::UpstreamAuth, "Codex refresh token missing")
            })?;
        Ok(ProviderCredentials {
            access_token: Some(self.access_token),
            refresh_token: Some(refresh_token),
            account_id: Some(account_id),
            metadata: None,
            config: None,
            expires_at,
            updated_at: Utc::now(),
            login_generation: previous.map_or(0, |credentials| credentials.login_generation),
        })
    }
}

fn jwt_claims(token: &str) -> Result<Value, ProxyError> {
    let payload = token
        .split('.')
        .nth(1)
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
        .ok_or_else(|| ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex token claims"))?;
    serde_json::from_slice(&payload)
        .map_err(|_| ProxyError::new(ErrorKind::UpstreamAuth, "Invalid Codex token claims"))
}

pub struct CodexProvider {
    store: PgStore,
    client: Client,
    auth: CodexAuth,
    responses_url: String,
    image_generations_url: String,
    image_edits_url: String,
    workers: TaskTracker,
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
    input_tokens: u64,
    output_tokens: u64,
}

impl CodexProvider {
    pub fn new(
        store: PgStore,
        client: Client,
        auth: CodexAuth,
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
            workers: TaskTracker::new(),
            metrics,
        }
    }

    fn authenticated_request(
        &self,
        url: &str,
        credentials: &ProviderCredentials,
    ) -> Result<reqwest::RequestBuilder, ProxyError> {
        let (Some(token), Some(account_id)) = (&credentials.access_token, &credentials.account_id)
        else {
            return Err(ProxyError::new(
                ErrorKind::UpstreamAuth,
                "Codex credentials unavailable",
            ));
        };
        Ok(self
            .client
            .post(url)
            .bearer_auth(token)
            .header("ChatGPT-Account-ID", account_id)
            .header("originator", "codex_cli_rs"))
    }

    async fn refresh_locked_credentials(
        &self,
        provider_id: &str,
        transaction: Transaction<'static, Postgres>,
        credentials: ProviderCredentials,
        refresh_stage: Stage,
    ) -> Result<ProviderCredentials, ProxyError> {
        let auth = self.auth.clone();
        let provider_id = provider_id.to_owned();
        let metrics = self.metrics.clone();
        // Request cancellation must not discard a rotated token before persistence.
        self.workers
            .spawn(async move {
                if credentials_need_refresh(credentials.expires_at, credentials.updated_at) {
                    let _timer = metrics.time_stage(refresh_stage);
                    let updated = auth.refresh(&credentials).await?;
                    PgStore::save_credentials(transaction, &provider_id, &updated, true).await?;
                    tracing::info!(provider_id, "OAuth credentials refreshed");
                    Ok(updated)
                } else {
                    transaction.commit().await.map_err(ProxyError::from)?;
                    Ok(credentials)
                }
            })
            .await
            .map_err(|_| ProxyError::new(ErrorKind::UpstreamAuth, "Codex credential task failed"))?
    }

    async fn request_credentials(
        &self,
        provider_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ProviderCredentials, ProxyError> {
        if cancellation.is_cancelled() {
            return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled"));
        }
        let timer = self.metrics.time_stage(Stage::CredentialRead);
        let loaded = tokio::select! {
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            result = self.store.credentials(provider_id, ProviderKind::Codex) => result,
        };
        drop(timer);
        let credentials = loaded?;
        if !credentials_need_refresh(credentials.expires_at, credentials.updated_at) {
            return Ok(credentials);
        }
        let timer = self.metrics.time_stage(Stage::CredentialLock);
        let locked = tokio::select! {
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            result = self.store.lock_credentials(provider_id, ProviderKind::Codex) => result,
        };
        drop(timer);
        let (transaction, current) = locked?;
        tokio::select! {
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            result = self.refresh_locked_credentials(provider_id, transaction, current, Stage::CredentialRefresh) => result,
        }
    }
}

async fn check_response(
    store: &PgStore,
    provider_id: &str,
    login_generation: i64,
    response: &reqwest::Response,
) -> Result<(), ProxyError> {
    store
        .save_quota(
            provider_id,
            login_generation,
            &quota_headers(response.headers()),
        )
        .await?;
    if response.status().is_success() {
        return Ok(());
    }
    let kind = match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ErrorKind::CredentialsRejected,
        StatusCode::TOO_MANY_REQUESTS => ErrorKind::QuotaExceeded,
        _ => ErrorKind::Upstream,
    };
    Err(ProxyError::new(kind, "Codex request rejected"))
}

fn content_parts(content: Vec<ContentPart>, text_type: &str) -> Value {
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
                part["image_url"] = Value::String(url);
                part
            }
        })
        .collect()
}

#[async_trait]
impl Provider for CodexProvider {
    async fn refresh_credentials(&self, provider_id: &str) -> Result<(), ProxyError> {
        let timer = self.metrics.time_stage(Stage::MaintenanceCredentialLock);
        let locked = self
            .store
            .try_lock_credentials(provider_id, ProviderKind::Codex)
            .await;
        drop(timer);
        let Some((transaction, credentials)) = locked? else {
            return Ok(());
        };
        self.refresh_locked_credentials(
            provider_id,
            transaction,
            credentials,
            Stage::MaintenanceCredentialRefresh,
        )
        .await?;
        Ok(())
    }

    async fn shutdown(&self) {
        self.workers.close();
        self.workers.wait().await;
    }

    async fn generate_image(
        &self,
        provider_id: &str,
        request: ImageRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let credentials = self.request_credentials(provider_id, &cancellation).await?;
        let mut body = json!({"model":request.model, "prompt":request.prompt});
        for (key, value) in [
            ("size", request.size),
            ("quality", request.quality),
            ("background", request.background),
        ] {
            if let Some(value) = value {
                body[key] = json!(value);
            }
        }
        let mut url = &self.image_generations_url;
        if !request.images.is_empty() {
            url = &self.image_edits_url;
            body["images"] = request
                .images
                .into_iter()
                .map(|image| {
                    let mut reference = json!({});
                    reference["image_url"] = Value::String(image);
                    reference
                })
                .collect();
        }
        // Codex CLI sends its turn ID here; a proxied request is its own turn.
        let upstream = self
            .authenticated_request(url, &credentials)?
            .header("x-codex-image-turn-id", uuid::Uuid::new_v4().to_string())
            .json(&body);
        let store = self.store.clone();
        let provider_id = provider_id.to_owned();
        // The request is sent from the stream so that generation time stays out of provider setup.
        Ok(Box::pin(async_stream::try_stream! {
            let mut response = upstream.send().await
                .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Codex request failed"))?;
            check_response(&store, &provider_id, credentials.login_generation, &response).await?;
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await
                .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Codex image response failed"))?
            {
                if body.len() + chunk.len() > MAX_IMAGE_RESPONSE_BYTES {
                    Err(ProxyError::new(ErrorKind::Upstream, "Codex image response too large"))?;
                }
                body.extend_from_slice(&chunk);
            }
            let image: ImageResponse = serde_json::from_slice(&body)
                .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Invalid Codex image response"))?;
            let data = image.data.into_iter().next().map(|data| data.b64_json)
                .filter(|data| !data.is_empty())
                .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Codex returned no image"))?;
            if let Some(usage) = image.usage {
                yield ProviderEvent::Usage(Usage { input_tokens: usage.input_tokens, output_tokens: usage.output_tokens, ..Usage::default() });
            }
            yield ProviderEvent::Image(data);
            yield ProviderEvent::Finished(FinishReason::Stop);
        }))
    }

    async fn infer(
        &self,
        provider_id: &str,
        request: InferenceRequest,
        cancellation: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let mut input = Vec::with_capacity(request.messages.len());
        for mut message in request.messages {
            if matches!(message.role, Role::Tool) {
                let mut item =
                    json!({"type":"function_call_output", "call_id":message.tool_call_id});
                item["output"] = match message.content.as_mut_slice() {
                    [
                        ContentPart {
                            content: Content::Text(text),
                            ..
                        },
                    ] => Value::String(std::mem::take(text)),
                    _ => content_parts(message.content, "input_text"),
                };
                input.push(item);
                continue;
            }
            let (role, content_type) = match message.role {
                Role::System | Role::Developer => ("developer", "input_text"),
                Role::User => ("user", "input_text"),
                Role::Assistant => ("assistant", "output_text"),
                Role::Tool => unreachable!(),
            };
            if !message.content.is_empty() || message.tool_calls.is_empty() {
                let mut item = json!({"type":"message", "role":role});
                item["content"] = content_parts(message.content, content_type);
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
                // Codex CLI never sends a hosted code interpreter, so the backend is not known to run one.
                Tool::CodeInterpreter => None,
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
        let credentials = self.request_credentials(provider_id, &cancellation).await?;
        let mut body = json!({"model":request.model, "stream":true, "store":false,
            "parallel_tool_calls":false, "reasoning":null, "include":[]});
        body["input"] = Value::Array(input);
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = tool_choice;
        if let Some(key) = request.prompt_cache_key {
            body["prompt_cache_key"] = Value::String(key);
        }
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            response = self.authenticated_request(&self.responses_url, &credentials)?
                .header("Accept", "text/event-stream")
                .json(&body).send() => response.map_err(|_| ProxyError::new(ErrorKind::Upstream, "Codex request failed"))?,
        };
        check_response(
            &self.store,
            provider_id,
            credentials.login_generation,
            &response,
        )
        .await?;
        let store = self.store.clone();
        let provider_id = provider_id.to_owned();
        let login_generation = credentials.login_generation;
        Ok(Box::pin(async_stream::try_stream! {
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
                let chunk = chunk.map_err(|_| ProxyError::new(ErrorKind::Upstream, "Codex stream failed"))?;
                for byte in chunk {
                    if byte != b'\n' {
                        if line.len() + data.len() >= MAX_FRAME_BYTES {
                            Err(ProxyError::new(ErrorKind::Upstream, "Codex stream event too large"))?;
                        }
                        line.push(byte);
                        continue;
                    }
                    if line.last() == Some(&b'\r') { line.pop(); }
                    if line.is_empty() {
                        if data.is_empty() { continue; }
                        let mut event: Value = serde_json::from_slice(&data)
                            .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Malformed Codex stream event"))?;
                        data.clear();
                        match event["type"].as_str() {
                            Some("response.output_text.delta") => {
                                let delta = match event["delta"].take() {
                                    Value::String(delta) => delta,
                                    _ => Err(ProxyError::new(ErrorKind::Upstream, "Malformed Codex text event"))?,
                                };
                                let characters = delta.chars().count();
                                if let (Some(output), Some(content)) = (event["output_index"].as_u64(), event["content_index"].as_u64()) {
                                    let (start, length) = text_parts.entry((output, content)).or_insert((text_characters, 0));
                                    if *start + *length != text_characters {
                                        Err(ProxyError::new(ErrorKind::Upstream, "Interleaved Codex text parts are unsupported"))?;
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
                                } else if item["type"] == "web_search_call" {
                                    yield search_item(item)?;
                                }
                            }
                            Some("response.function_call_arguments.delta" | "response.function_call_arguments.done") => {
                                let key = event["item_id"].as_str().ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Invalid Codex tool event"))?;
                                let call = calls.get_mut(key).ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Codex tool arguments without call"))?;
                                let done = event["type"] == "response.function_call_arguments.done";
                                let arguments = event[if done {"arguments"} else {"delta"}].as_str()
                                    .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Invalid Codex tool arguments"))?;
                                if let Some(delta) = call.append(arguments, done)? { yield delta; }
                            }
                            Some("response.web_search_call.in_progress" | "response.web_search_call.searching" | "response.web_search_call.completed") => {
                                let id = event["item_id"].as_str().ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Invalid Codex web search event"))?.to_owned();
                                let status = match event["type"].as_str() {
                                    Some("response.web_search_call.in_progress") => ServerToolStatus::InProgress,
                                    Some("response.web_search_call.searching") => ServerToolStatus::Running,
                                    _ => ServerToolStatus::Completed,
                                };
                                yield ProviderEvent::ServerTool { id, call: ServerToolCall::WebSearch(None), status };
                            }
                            Some("response.output_text.annotation.added") => {
                                let annotation = &event["annotation"];
                                if annotation["type"] == "url_citation" {
                                    let part = event["output_index"].as_u64().zip(event["content_index"].as_u64())
                                        .and_then(|key| text_parts.get(&key))
                                        .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Codex citation has no text part"))?;
                                    yield citation(annotation, part.0, part.1)?;
                                }
                            }
                            Some("codex.rate_limits") => {
                                let windows = quota_event(&event);
                                if !windows.is_empty() { store.save_quota(&provider_id, login_generation, &windows).await?; }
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
                                        yield ProviderEvent::Usage(Usage { input_tokens, cached_tokens, output_tokens, cost_usd: None });
                                    } else {
                                        Err(ProxyError::new(ErrorKind::Upstream, "Invalid Codex usage"))?;
                                    }
                                }
                                let finish = match event["type"].as_str() {
                                    Some("response.completed") if event["response"].is_object() => {
                                        if calls.values().any(|call| !call.completed) {
                                            Err(ProxyError::new(ErrorKind::Upstream, "Codex response contains unfinished tool calls"))?;
                                        }
                                        if calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls }
                                    },
                                    Some("response.incomplete") if event["response"]["incomplete_details"]["reason"] == "max_output_tokens" => FinishReason::Length,
                                    _ => Err(ProxyError::new(ErrorKind::Upstream, "Codex generation failed or incomplete"))?,
                                };
                                yield ProviderEvent::Finished(finish);
                                terminated = true;
                                break 'stream;
                            }
                            Some("error") => Err(ProxyError::new(ErrorKind::Upstream, "Codex generation failed"))?,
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
            if !terminated { Err(ProxyError::new(ErrorKind::Upstream, "Codex stream ended without a terminal event"))?; }
        }))
    }
}

fn quota_headers(headers: &HeaderMap) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    for (name, value) in headers {
        let Some(prefix) = name
            .as_str()
            .strip_suffix("-used-percent")
            .filter(|prefix| {
                prefix.starts_with("x-codex-")
                    && (prefix.ends_with("-primary") || prefix.ends_with("-secondary"))
            })
        else {
            continue;
        };
        let Some(used) = value
            .to_str()
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|used| used.is_finite() && *used >= 0.0)
        else {
            continue;
        };
        let resets_at = headers
            .get(format!("{prefix}-reset-at"))
            .and_then(|value| value.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .and_then(|seconds| DateTime::from_timestamp(seconds, 0));
        windows.push(QuotaWindow {
            key: prefix.trim_start_matches("x-").replace('-', "_"),
            observed_at: Utc::now(),
            remaining_fraction: (1.0 - used / 100.0).max(0.0),
            resets_at,
        });
    }
    windows
}

fn quota_event(event: &Value) -> Vec<QuotaWindow> {
    let meter = event["metered_limit_name"]
        .as_str()
        .or_else(|| event["limit_name"].as_str())
        .unwrap_or("codex")
        .replace('-', "_");
    let mut windows = Vec::new();
    for name in ["primary", "secondary"] {
        let window = &event["rate_limits"][name];
        let Some(used) = window["used_percent"]
            .as_f64()
            .filter(|used| used.is_finite() && *used >= 0.0)
        else {
            continue;
        };
        windows.push(QuotaWindow {
            key: format!("{meter}_{name}"),
            observed_at: Utc::now(),
            remaining_fraction: (1.0 - used / 100.0).max(0.0),
            resets_at: window["reset_at"]
                .as_i64()
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
        });
    }
    windows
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
                ProxyError::new(ErrorKind::Upstream, "Inconsistent Codex tool arguments")
            })?
        } else {
            if self.completed {
                return Err(ProxyError::new(
                    ErrorKind::Upstream,
                    "Codex tool arguments after completion",
                ));
            }
            arguments
        };
        if self.arguments.len() + delta.len() > MAX_FRAME_BYTES {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Codex tool arguments too large",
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
            "Invalid Codex function call",
        ));
    };
    if let Some(call) = calls.get_mut(key) {
        if call.id != id || call.name != name {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Inconsistent Codex function call",
            ));
        }
        return call.append(arguments, done);
    }
    if arguments.len() > MAX_FRAME_BYTES {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "Codex tool arguments too large",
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

fn search_item(item: &Value) -> Result<ProviderEvent, ProxyError> {
    let id = item["id"]
        .as_str()
        .ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Invalid Codex web search"))?
        .to_owned();
    let status = match item["status"].as_str() {
        Some("in_progress") => ServerToolStatus::InProgress,
        Some("searching") => ServerToolStatus::Running,
        Some("completed") => ServerToolStatus::Completed,
        Some("failed") => ServerToolStatus::Failed,
        _ => {
            return Err(ProxyError::new(
                ErrorKind::Upstream,
                "Invalid Codex web search status",
            ));
        }
    };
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
            "Invalid Codex citation",
        ));
    };
    let start_index = usize::try_from(start)
        .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Invalid Codex citation"))?;
    let end_index = usize::try_from(end)
        .map_err(|_| ProxyError::new(ErrorKind::Upstream, "Invalid Codex citation"))?;
    if start_index > end_index || end_index > text_length {
        return Err(ProxyError::new(
            ErrorKind::Upstream,
            "Invalid Codex citation",
        ));
    }
    Ok(ProviderEvent::Citation {
        url: url.to_owned(),
        title: title.to_owned(),
        start_index: start_index + offset,
        end_index: end_index + offset,
    })
}
