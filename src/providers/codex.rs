use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use reqwest::{Client, StatusCode, header::HeaderMap};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{auth_json, credentials_need_refresh};

use crate::{
    core::{ErrorKind, ProviderKind, ProxyError},
    metrics::{Metrics, Stage},
    store::{PgStore, ProviderCredentials, QuotaWindow},
};

// Protocol follows openai/codex 091008729d5572712ac08964a9602eb71cf31428, codex-rs/login/src.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

#[derive(Clone)]
pub struct CodexAuth {
    client: Client,
    issuer: String,
    workers: TaskTracker,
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
            workers: TaskTracker::new(),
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

impl CodexAuth {
    async fn refresh_locked_credentials(
        &self,
        provider_id: &str,
        transaction: Transaction<'static, Postgres>,
        credentials: ProviderCredentials,
        metrics: &Arc<Metrics>,
        refresh_stage: Stage,
    ) -> Result<ProviderCredentials, ProxyError> {
        let auth = self.clone();
        let provider_id = provider_id.to_owned();
        let metrics = metrics.clone();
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

    pub(super) async fn request_credentials(
        &self,
        store: &PgStore,
        metrics: &Arc<Metrics>,
        provider_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ProviderCredentials, ProxyError> {
        let credentials = super::read_credentials(
            store,
            metrics,
            provider_id,
            ProviderKind::Codex,
            cancellation,
        )
        .await?;
        if !credentials_need_refresh(credentials.expires_at, credentials.updated_at) {
            return Ok(credentials);
        }
        let timer = metrics.time_stage(Stage::CredentialLock);
        let locked = tokio::select! {
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            result = store.lock_credentials(provider_id, ProviderKind::Codex) => result,
        };
        drop(timer);
        let (transaction, current) = locked?;
        tokio::select! {
            _ = cancellation.cancelled() => Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
            result = self.refresh_locked_credentials(provider_id, transaction, current, metrics, Stage::CredentialRefresh) => result,
        }
    }

    pub(super) async fn refresh_credentials(
        &self,
        store: &PgStore,
        metrics: &Arc<Metrics>,
        provider_id: &str,
    ) -> Result<(), ProxyError> {
        let timer = metrics.time_stage(Stage::MaintenanceCredentialLock);
        let locked = store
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
            metrics,
            Stage::MaintenanceCredentialRefresh,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn shutdown(&self) {
        self.workers.close();
        self.workers.wait().await;
    }
}

pub(super) fn quota_headers(headers: &HeaderMap) -> Vec<QuotaWindow> {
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

pub(super) fn quota_event(event: &Value) -> Vec<QuotaWindow> {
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
