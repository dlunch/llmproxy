pub mod anthropic;
pub mod claude;
pub mod codex;
pub mod openai;
pub mod openai_compatible;

use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use reqwest::{Response, StatusCode};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    core::{ErrorKind, Provider, ProviderKind, ProxyError, UpstreamRejection, Usage},
    metrics::{Metrics, Stage},
    store::{PgStore, ProviderCredentials},
};

pub async fn maintain_credentials(
    store: PgStore,
    providers: HashMap<ProviderKind, Arc<dyn Provider>>,
    stop: CancellationToken,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = interval.tick() => {},
        }
        let configured = match store.enabled_providers().await {
            Ok(providers) => providers,
            Err(error) => {
                tracing::warn!(
                    error_kind = error.kind.as_str(),
                    "Cannot load providers for credential refresh"
                );
                continue;
            }
        };
        // Once refresh starts, drain it through persistence even during shutdown.
        stream::iter(configured.iter())
            .for_each_concurrent(4, |(provider_id, kind, login_generation)| {
                let provider = providers.get(kind);
                let stop = &stop;
                let store = &store;
                async move {
                    if stop.is_cancelled() {
                        return;
                    }
                    let Some(provider) = provider else { return };
                    let Err(error) = provider.refresh_credentials(provider_id).await else {
                        return;
                    };
                    tracing::warn!(
                        provider_id,
                        error_kind = error.kind.as_str(),
                        "OAuth credential refresh failed"
                    );
                    if matches!(error.kind, ErrorKind::CredentialsRejected)
                        && let Err(error) = store
                            .reject_credentials(provider_id, *login_generation)
                            .await
                    {
                        tracing::warn!(
                            provider_id,
                            error_kind = error.kind.as_str(),
                            "Cannot record rejected credentials"
                        );
                    }
                }
            })
            .await;
    }
}

async fn read_credentials(
    store: &PgStore,
    metrics: &Metrics,
    provider_id: &str,
    kind: ProviderKind,
    cancellation: &CancellationToken,
) -> Result<ProviderCredentials, ProxyError> {
    let _timer = metrics.time_stage(Stage::CredentialRead);
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
        result = store.credentials(provider_id, kind) => result,
    }
}

async fn check_api_response(response: Response, provider: &str) -> Result<Response, ProxyError> {
    let (kind, message) = match response.status() {
        status if status.is_success() => return Ok(response),
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => {
            (ErrorKind::InvalidRequest, "rejected the request")
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            (ErrorKind::CredentialsRejected, "rejected the API key")
        }
        StatusCode::PAYMENT_REQUIRED => (ErrorKind::QuotaExceeded, "credits are exhausted"),
        StatusCode::TOO_MANY_REQUESTS => (ErrorKind::QuotaExceeded, "rate limit reached"),
        _ => (ErrorKind::Upstream, "request rejected"),
    };
    Err(rejection(response, kind, format!("{provider} {message}")).await)
}

/// Only an invalid request forwards the upstream explanation to the client.
async fn rejection(mut response: Response, kind: ErrorKind, message: String) -> ProxyError {
    let status = response.status();
    let mut body = Vec::new();
    // An unauthorized response can quote the credentials, which must not reach the logs.
    if status != StatusCode::UNAUTHORIZED {
        while let Ok(Some(chunk)) = response.chunk().await {
            if body.len() + chunk.len() > 1024 * 1024 {
                break;
            }
            body.extend_from_slice(&chunk);
        }
    }
    let mut error = ProxyError::new(kind, message);
    if matches!(kind, ErrorKind::InvalidRequest)
        && let Ok(explanation) = serde_json::from_slice::<Value>(&body)
        && let Some(explanation) = explanation["error"]["message"].as_str()
    {
        error.message = explanation.to_owned();
    }
    body.truncate(4096);
    error.upstream = Some(UpstreamRejection {
        status: status.as_u16(),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    error
}

pub(crate) fn credentials_need_refresh(
    expires_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
) -> bool {
    let now = Utc::now();
    match expires_at {
        Some(expiry) => {
            expiry <= now + chrono::Duration::minutes(5)
                || updated_at <= now - chrono::Duration::hours(24)
        }
        None => updated_at <= now - chrono::Duration::hours(1),
    }
}

pub(crate) async fn auth_json(mut response: Response) -> Result<Value, ProxyError> {
    if !response.status().is_success() {
        return Err(ProxyError::new(
            ErrorKind::UpstreamAuth,
            "OAuth request rejected",
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ProxyError::new(ErrorKind::UpstreamAuth, "OAuth response failed"))?
    {
        if body.len() + chunk.len() > 1024 * 1024 {
            return Err(ProxyError::new(
                ErrorKind::UpstreamAuth,
                "OAuth response too large",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| ProxyError::new(ErrorKind::UpstreamAuth, "Invalid OAuth response"))
}

/// Reads Anthropic Messages usage, counting cache reads and writes as input.
pub(crate) fn parse_usage(value: &Value) -> Result<Option<Usage>, ProxyError> {
    if value.is_null() {
        return Ok(None);
    }
    let invalid = || ProxyError::new(ErrorKind::Upstream, "Invalid Anthropic usage");
    let input = value["input_tokens"].as_u64().ok_or_else(invalid)?;
    let output = value["output_tokens"].as_u64().ok_or_else(invalid)?;
    let [cached, created] = ["cache_read_input_tokens", "cache_creation_input_tokens"].map(|key| {
        match value.get(key) {
            None | Some(Value::Null) => Ok(0),
            Some(value) => value.as_u64().ok_or_else(invalid),
        }
    });
    let (cached, created) = (cached?, created?);
    let total = input
        .checked_add(cached)
        .and_then(|total| total.checked_add(created))
        .ok_or_else(invalid)?;
    Ok(Some(Usage {
        input_tokens: total,
        cached_tokens: cached,
        output_tokens: output,
        cost_usd: None,
    }))
}
