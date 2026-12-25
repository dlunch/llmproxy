mod auth;
pub mod oauth;

use auth::AccountId;
pub use auth::ManagementJwt;

use std::{collections::HashSet, sync::Arc};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    middleware,
    routing::{delete, get, post, put},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tower_http::cors::CorsLayer;
use uuid::Uuid;

use crate::{
    core::{ErrorKind, ProviderKind, ProxyError, UpstreamApi},
    network::is_public,
    store::{
        PgStore,
        management::{
            ManagedAccount, ManagedApiToken, ManagedProvider, RoutingConfiguration, TokenMetrics,
            UsageBucket, UsageGranularity,
        },
    },
};

#[derive(Clone)]
pub struct ManagementState {
    pub(crate) store: PgStore,
    pub(crate) password_jobs: Arc<Semaphore>,
    pub(crate) cookie_secure: bool,
    jwt: Arc<ManagementJwt>,
    pub(crate) oauth: Arc<oauth::OAuthManager>,
}

impl ManagementState {
    pub fn new(
        store: PgStore,
        oauth: Arc<oauth::OAuthManager>,
        cookie_secure: bool,
        jwt: ManagementJwt,
    ) -> Self {
        Self {
            store,
            password_jobs: Arc::new(Semaphore::new(4)),
            cookie_secure,
            jwt: Arc::new(jwt),
            oauth,
        }
    }
}

pub fn router(state: ManagementState, dashboard_origin: Option<HeaderValue>) -> Router {
    let authenticated = Router::new()
        .route("/session", delete(auth::logout))
        .route("/account", get(account).patch(update_account))
        .route("/api-tokens", get(api_tokens).post(create_api_token))
        .route("/api-tokens/{id}", delete(revoke_api_token))
        .route("/api-tokens/{id}/metrics", get(token_metrics))
        .route("/usage", get(usage))
        .route("/providers", get(providers).post(register_provider))
        .route("/providers/{id}", get(provider).patch(update_provider))
        .route("/providers/{id}/api-key", put(save_api_key))
        .route("/routing", get(routing).put(replace_routing))
        .merge(oauth::router());
    let app = Router::new()
        .nest(
            "/management",
            Router::new()
                .route("/accounts", post(auth::signup))
                .route("/sessions", post(auth::login))
                .merge(authenticated)
                .layer(middleware::from_fn(auth::management_headers))
                .layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .with_state(state);
    if let Some(origin) = dashboard_origin {
        app.layer(
            CorsLayer::new()
                .allow_origin([origin])
                .allow_credentials(true)
                .allow_methods([
                    Method::GET,
                    Method::POST,
                    Method::PATCH,
                    Method::PUT,
                    Method::DELETE,
                ])
                .allow_headers([
                    header::CONTENT_TYPE,
                    HeaderName::from_static("x-llmproxy-management"),
                ]),
        )
    } else {
        app
    }
}

pub(super) fn read_json<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ProxyError> {
    body.map(|Json(body)| body)
        .map_err(|_| ProxyError::new(ErrorKind::InvalidRequest, "Invalid JSON request"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelRequest {
    label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderRequest {
    kind: ProviderKind,
    label: String,
    enabled: Option<bool>,
    base_url: Option<String>,
    api: Option<UpstreamApi>,
    api_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderPatch {
    label: Option<String>,
    enabled: Option<bool>,
    base_url: Option<String>,
    api: Option<UpstreamApi>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiKeyRequest {
    api_key: String,
}

#[derive(Serialize)]
struct IssuedApiToken {
    #[serde(flatten)]
    metadata: ManagedApiToken,
    token: String,
}

fn label(value: &str) -> Result<&str, ProxyError> {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Label must contain 1 to 256 bytes",
        ));
    }
    Ok(value)
}

async fn base_url(value: &str) -> Result<&str, ProxyError> {
    let value = value.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(value)
        .ok()
        .filter(|url| {
            value.len() <= 2048
                && matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .ok_or_else(|| {
            ProxyError::new(
                ErrorKind::InvalidRequest,
                "Base URL must be an HTTP or HTTPS URL without credentials, a query, or a fragment",
            )
        })?;
    let host = url
        .host_str()
        .expect("HTTP URLs have a host")
        .trim_matches(['[', ']']);
    // Literals always resolve. A name that does not resolve yet is checked again when connecting.
    if let Ok(mut addresses) = tokio::net::lookup_host((host, 0)).await
        && addresses.any(|address| !is_public(address.ip()))
    {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Base URL must not point to a private or local network",
        ));
    }
    Ok(value)
}

async fn account(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
) -> Result<Json<ManagedAccount>, ProxyError> {
    Ok(Json(state.store.managed_account(account_id).await?))
}

async fn update_account(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    body: Result<Json<LabelRequest>, JsonRejection>,
) -> Result<Json<ManagedAccount>, ProxyError> {
    let body = read_json(body)?;
    Ok(Json(
        state
            .store
            .update_account_label(account_id, label(&body.label)?)
            .await?,
    ))
}

async fn api_tokens(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
) -> Result<Json<Vec<ManagedApiToken>>, ProxyError> {
    Ok(Json(state.store.api_tokens(account_id).await?))
}

async fn create_api_token(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    body: Result<Json<LabelRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<IssuedApiToken>), ProxyError> {
    let body = read_json(body)?;
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let metadata = state
        .store
        .create_api_token(
            account_id,
            label(&body.label)?,
            &Sha256::digest(token.as_bytes()),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(IssuedApiToken { metadata, token }),
    ))
}

async fn revoke_api_token(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ProxyError> {
    state.store.revoke_api_token(account_id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn token_metrics(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    Path(id): Path<Uuid>,
) -> Result<Json<TokenMetrics>, ProxyError> {
    Ok(Json(state.store.token_metrics(account_id, id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageQuery {
    granularity: UsageGranularity,
    time_zone: String,
    token_id: Option<Uuid>,
    provider_id: Option<String>,
    upstream_model: Option<String>,
}

async fn usage(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    query: Result<Query<UsageQuery>, QueryRejection>,
) -> Result<Json<Vec<UsageBucket>>, ProxyError> {
    let Query(query) =
        query.map_err(|_| ProxyError::new(ErrorKind::InvalidRequest, "Invalid usage query"))?;
    Ok(Json(
        state
            .store
            .usage_series(
                account_id,
                query.token_id,
                query.provider_id.as_deref(),
                query.upstream_model.as_deref(),
                query.granularity,
                &query.time_zone,
            )
            .await?,
    ))
}

async fn providers(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
) -> Result<Json<Vec<ManagedProvider>>, ProxyError> {
    Ok(Json(state.store.managed_providers(account_id).await?))
}

async fn provider(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    Path(id): Path<String>,
) -> Result<Json<ManagedProvider>, ProxyError> {
    Ok(Json(state.store.owned_provider(account_id, &id).await?))
}

async fn register_provider(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    body: Result<Json<ProviderRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ManagedProvider>), ProxyError> {
    let body = read_json(body)?;
    let compatible = matches!(body.kind, ProviderKind::OpenAiCompatible);
    if body.base_url.is_some() != compatible || body.api.is_some() != compatible {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "OpenAI-compatible providers, and only those, require base_url and api",
        ));
    }
    if body.api_key.is_some() != body.kind.uses_api_key() {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "API-key providers, and only those, require api_key",
        ));
    }
    let api_key = body.api_key.as_deref().map(api_key).transpose()?;
    let base_url = match body.base_url.as_deref() {
        Some(value) => Some(base_url(value).await?),
        None => None,
    };
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .store
                .register_provider(
                    account_id,
                    body.kind,
                    label(&body.label)?,
                    body.enabled.unwrap_or(true),
                    base_url.zip(body.api),
                    api_key,
                )
                .await?,
        ),
    ))
}

async fn update_provider(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    Path(id): Path<String>,
    body: Result<Json<ProviderPatch>, JsonRejection>,
) -> Result<Json<ManagedProvider>, ProxyError> {
    let body = read_json(body)?;
    let endpoint_changed = body.base_url.is_some() || body.api.is_some();
    if body.label.is_none() && body.enabled.is_none() && !endpoint_changed {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Provider patch is empty",
        ));
    }
    let label = body.label.as_deref().map(label).transpose()?;
    let base_url = match body.base_url.as_deref() {
        Some(value) => Some(base_url(value).await?),
        None => None,
    };
    if endpoint_changed
        && !matches!(
            state.store.owned_provider(account_id, &id).await?.kind,
            ProviderKind::OpenAiCompatible
        )
    {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "This provider has a fixed endpoint",
        ));
    }
    Ok(Json(
        state
            .store
            .update_provider(account_id, &id, label, body.enabled, base_url, body.api)
            .await?,
    ))
}

fn api_key(value: &str) -> Result<&str, ProxyError> {
    let value = value.trim();
    // The key is sent verbatim in an HTTP header.
    if value.is_empty() || value.len() > 1024 || !value.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "API key must contain 1 to 1024 printable ASCII characters",
        ));
    }
    Ok(value)
}

async fn save_api_key(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    Path(id): Path<String>,
    body: Result<Json<ApiKeyRequest>, JsonRejection>,
) -> Result<Json<ManagedProvider>, ProxyError> {
    let body = read_json(body)?;
    let api_key = api_key(&body.api_key)?;
    let provider = state.store.owned_provider(account_id, &id).await?;
    if !provider.kind.uses_api_key() {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "This provider does not accept an API key",
        ));
    }
    state.store.save_api_key(&id, api_key).await?;
    Ok(Json(ManagedProvider {
        authenticated: true,
        credentials_rejected: false,
        ..provider
    }))
}

async fn routing(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
) -> Result<Json<RoutingConfiguration>, ProxyError> {
    Ok(Json(state.store.routing_configuration(account_id).await?))
}

async fn replace_routing(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
    body: Result<Json<RoutingConfiguration>, JsonRejection>,
) -> Result<Json<RoutingConfiguration>, ProxyError> {
    let body = read_json(body)?;
    if body.routes.len() > 1000 {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "At most 1000 model routes are supported",
        ));
    }
    let mut mappings = HashSet::new();
    for route in &body.routes {
        if [&route.model, &route.provider_id, &route.upstream_model]
            .iter()
            .any(|value| value.is_empty() || value.len() > 256 || value.trim() != value.as_str())
        {
            return Err(ProxyError::new(
                ErrorKind::InvalidRequest,
                "Route names must contain 1 to 256 bytes without surrounding whitespace",
            ));
        }
        if !mappings.insert((&route.model, &route.provider_id)) {
            return Err(ProxyError::new(
                ErrorKind::InvalidRequest,
                "Duplicate model/provider mapping",
            ));
        }
    }
    state.store.replace_routing(account_id, &body).await?;
    Ok(Json(body))
}
