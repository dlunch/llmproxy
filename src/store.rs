use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

pub mod management;
pub(crate) mod oauth;

use crate::core::{
    AccountUsage, ErrorKind, Principal, ProviderKind, ProxyError, Route, RoutingContext,
    UpstreamApi, Usage,
};

#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
}

#[derive(sqlx::FromRow)]
pub struct ProviderCredentials {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub account_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub metadata: Option<serde_json::Value>,
    pub config: Option<serde_json::Value>,
    pub updated_at: DateTime<Utc>,
    #[sqlx(default)]
    pub login_generation: i64,
}

#[derive(sqlx::FromRow)]
pub struct CompatibleEndpoint {
    pub base_url: String,
    pub api: UpstreamApi,
    pub api_key: String,
}

fn missing_credentials(kind: ProviderKind) -> ProxyError {
    let message = match kind {
        ProviderKind::Codex => "Codex credentials unavailable",
        ProviderKind::Claude => "Claude subscription credentials are not configured",
        ProviderKind::Anthropic => "Anthropic API key is not configured",
        ProviderKind::OpenAi => "OpenAI API key is not configured",
        ProviderKind::OpenAiCompatible => "OpenAI-compatible API key is not configured",
    };
    ProxyError::new(ErrorKind::UpstreamAuth, message)
}

pub struct QuotaWindow {
    pub key: String,
    pub observed_at: DateTime<Utc>,
    pub remaining_fraction: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

pub struct ProviderState {
    pub provider_id: String,
    pub login_generation: i64,
    pub credentials_rejected: bool,
    pub accumulated_tokens: u64,
    pub quota: Vec<QuotaWindow>,
}

pub struct NewRequest<'a> {
    pub id: Uuid,
    pub account_id: Uuid,
    pub token_id: Uuid,
    pub requested_model: &'a str,
    pub provider_id: &'a str,
    pub upstream_model: &'a str,
    pub started_at: DateTime<Utc>,
    pub deadline_at: DateTime<Utc>,
}

impl From<sqlx::Error> for ProxyError {
    fn from(_: sqlx::Error) -> Self {
        Self::new(ErrorKind::Persistence, "Database operation failed")
    }
}

impl PgStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn migrate(&self) -> Result<(), ProxyError> {
        sqlx::migrate!()
            .run(&self.pool)
            .await
            .map_err(|_| ProxyError::new(ErrorKind::Persistence, "Database migration failed"))
    }

    pub async fn authenticate_token(&self, digest: &[u8]) -> Result<Option<Principal>, ProxyError> {
        Ok(sqlx::query_as("SELECT t.id AS token_id,t.account_id FROM api_tokens t JOIN accounts a ON a.id=t.account_id WHERE t.token_hash=$1 AND t.revoked_at IS NULL AND a.enabled")
            .bind(digest).fetch_optional(&self.pool).await?)
    }

    pub async fn begin_request(&self, request: NewRequest<'_>) -> Result<(), ProxyError> {
        sqlx::query("INSERT INTO requests (id,api_token_id,requested_model,provider_id,upstream_model,started_at,deadline_at,account_id,outcome) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'running')")
            .bind(request.id).bind(request.token_id).bind(request.requested_model)
            .bind(request.provider_id).bind(request.upstream_model)
            .bind(request.started_at).bind(request.deadline_at).bind(request.account_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn reroute_request(
        &self,
        id: Uuid,
        provider_id: &str,
        upstream_model: &str,
    ) -> Result<(), ProxyError> {
        sqlx::query("UPDATE requests SET provider_id=$2,upstream_model=$3 WHERE id=$1 AND outcome='running'")
            .bind(id).bind(provider_id).bind(upstream_model)
            .execute(&self.pool).await?;
        Ok(())
    }

    /// Ignored when a newer login replaced the rejected credentials.
    pub async fn reject_credentials(
        &self,
        provider_id: &str,
        login_generation: i64,
    ) -> Result<(), ProxyError> {
        sqlx::query("UPDATE provider_instances SET rejected_login_generation=$2 WHERE id=$1 AND login_generation=$2")
            .bind(provider_id).bind(login_generation)
            .execute(&self.pool).await?;
        Ok(())
    }

    pub async fn finish_request(
        &self,
        id: Uuid,
        outcome: &str,
        error: Option<ErrorKind>,
        usage: Option<&Usage>,
    ) -> Result<(), ProxyError> {
        let counts = usage
            .map(|usage| {
                let count = |value: u64| {
                    i64::try_from(value).map_err(|_| {
                        ProxyError::new(ErrorKind::Upstream, "Invalid upstream token count")
                    })
                };
                Ok::<_, ProxyError>((
                    count(usage.input_tokens)?,
                    count(usage.cached_tokens)?,
                    count(usage.output_tokens)?,
                ))
            })
            .transpose()?;
        let result = sqlx::query("UPDATE requests SET outcome=$2,error_kind=$3,input_tokens=$4,cached_tokens=$5,output_tokens=$6,cost_usd=$7,finished_at=now() WHERE id=$1 AND outcome='running'")
            .bind(id).bind(outcome).bind(error.map(ErrorKind::as_str))
            .bind(counts.map(|c| c.0)).bind(counts.map(|c| c.1)).bind(counts.map(|c| c.2))
            .bind(usage.and_then(|usage| usage.cost_usd))
            .execute(&self.pool).await?;
        if result.rows_affected() == 0 {
            return Err(ProxyError::new(
                ErrorKind::Persistence,
                "Request was already finalized",
            ));
        }
        Ok(())
    }

    pub async fn routing_snapshot(
        &self,
        account_id: Uuid,
        model: &str,
    ) -> Result<(RoutingContext, Vec<Route>), ProxyError> {
        let rows = sqlx::query("SELECT a.input_tokens,a.output_tokens,a.routing_strategy,m.model,m.provider_id,m.upstream_model,m.priority,p.kind,p.label FROM accounts a LEFT JOIN (provider_instances p JOIN provider_models m ON m.provider_id=p.id AND m.model=$2) ON p.account_id=a.id AND p.enabled AND p.kind IS NOT NULL WHERE a.id=$1 AND a.enabled ORDER BY m.provider_id")
            .bind(account_id).bind(model).fetch_all(&self.pool).await?;
        let first = rows
            .first()
            .ok_or_else(|| ProxyError::new(ErrorKind::Unauthorized, "Account unavailable"))?;
        let context = RoutingContext {
            usage: AccountUsage {
                account_id,
                input_tokens: first.try_get::<i64, _>("input_tokens")? as u64,
                output_tokens: first.try_get::<i64, _>("output_tokens")? as u64,
            },
            strategy: first.try_get("routing_strategy")?,
        };
        let mut routes = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(provider_id) = row.try_get::<Option<String>, _>("provider_id")? {
                routes.push(Route {
                    model: row.try_get("model")?,
                    provider_id,
                    provider_kind: row.try_get("kind")?,
                    provider_label: row.try_get("label")?,
                    upstream_model: row.try_get("upstream_model")?,
                    priority: row.try_get("priority")?,
                });
            }
        }
        Ok((context, routes))
    }

    pub async fn routed_models(&self, account_id: Uuid) -> Result<Vec<String>, ProxyError> {
        Ok(sqlx::query_scalar("SELECT DISTINCT m.model FROM provider_models m JOIN provider_instances p ON p.id=m.provider_id WHERE p.account_id=$1 AND p.enabled AND p.kind IS NOT NULL ORDER BY m.model")
            .bind(account_id).fetch_all(&self.pool).await?)
    }

    pub async fn provider_states(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<ProviderState>, ProxyError> {
        let rows = sqlx::query("SELECT p.id,p.login_generation,p.rejected_login_generation IS NOT DISTINCT FROM p.login_generation AS credentials_rejected,p.input_tokens + p.output_tokens AS accumulated_tokens,q.window_key,q.observed_at,q.remaining_fraction,q.resets_at FROM provider_instances p LEFT JOIN provider_quota q ON q.provider_id=p.id AND q.login_generation=p.login_generation WHERE p.account_id=$1 AND p.enabled AND p.kind IS NOT NULL ORDER BY p.id")
            .bind(account_id).fetch_all(&self.pool).await?;
        let mut states = Vec::<ProviderState>::new();
        for row in rows {
            let provider: &str = row.try_get("id")?;
            if states
                .last()
                .is_none_or(|state| state.provider_id != provider)
            {
                states.push(ProviderState {
                    provider_id: provider.to_owned(),
                    login_generation: row.try_get("login_generation")?,
                    credentials_rejected: row.try_get("credentials_rejected")?,
                    accumulated_tokens: row.try_get::<i64, _>("accumulated_tokens")? as u64,
                    quota: Vec::new(),
                });
            }
            if let Some(key) = row.try_get::<Option<String>, _>("window_key")? {
                states
                    .last_mut()
                    .expect("provider row was initialized")
                    .quota
                    .push(QuotaWindow {
                        key,
                        observed_at: row.try_get("observed_at")?,
                        remaining_fraction: row.try_get("remaining_fraction")?,
                        resets_at: row.try_get("resets_at")?,
                    });
            }
        }
        Ok(states)
    }

    pub async fn enabled_providers(&self) -> Result<Vec<(String, ProviderKind, i64)>, ProxyError> {
        Ok(sqlx::query_as("SELECT p.id,p.kind,p.login_generation FROM provider_instances p JOIN accounts a ON a.id=p.account_id WHERE p.enabled AND a.enabled AND p.kind IS NOT NULL ORDER BY p.id")
            .fetch_all(&self.pool).await?)
    }

    pub async fn credentials(
        &self,
        provider_id: &str,
        kind: ProviderKind,
    ) -> Result<ProviderCredentials, ProxyError> {
        sqlx::query_as("SELECT c.*,p.login_generation FROM provider_credentials c JOIN provider_instances p ON p.id=c.provider_id WHERE c.provider_id=$1 AND p.kind=$2")
            .bind(provider_id).bind(kind).fetch_optional(&self.pool).await?
            .ok_or_else(|| missing_credentials(kind))
    }

    pub async fn compatible_endpoint(
        &self,
        provider_id: &str,
    ) -> Result<CompatibleEndpoint, ProxyError> {
        sqlx::query_as("SELECT p.base_url,p.api,c.access_token AS api_key FROM provider_credentials c JOIN provider_instances p ON p.id=c.provider_id WHERE p.id=$1 AND p.kind=$2")
            .bind(provider_id).bind(ProviderKind::OpenAiCompatible).fetch_optional(&self.pool).await?
            .ok_or_else(|| missing_credentials(ProviderKind::OpenAiCompatible))
    }

    pub async fn lock_credentials(
        &self,
        provider_id: &str,
        kind: ProviderKind,
    ) -> Result<(Transaction<'static, Postgres>, ProviderCredentials), ProxyError> {
        let mut transaction = self.pool.begin().await?;
        let credentials = sqlx::query_as("SELECT c.* FROM provider_credentials c JOIN provider_instances p ON p.id=c.provider_id WHERE c.provider_id=$1 AND p.kind=$2 FOR UPDATE OF c")
            .bind(provider_id).bind(kind).fetch_optional(&mut *transaction).await?
            .ok_or_else(|| missing_credentials(kind))?;
        Self::locked_credentials(transaction, provider_id, credentials).await
    }

    pub async fn try_lock_credentials(
        &self,
        provider_id: &str,
        kind: ProviderKind,
    ) -> Result<Option<(Transaction<'static, Postgres>, ProviderCredentials)>, ProxyError> {
        let mut transaction = self.pool.begin().await?;
        let credentials = sqlx::query_as("SELECT c.* FROM provider_credentials c JOIN provider_instances p ON p.id=c.provider_id JOIN accounts a ON a.id=p.account_id WHERE c.provider_id=$1 AND p.kind=$2 AND p.enabled AND a.enabled AND c.refresh_token<>'' FOR UPDATE OF c SKIP LOCKED")
            .bind(provider_id).bind(kind).fetch_optional(&mut *transaction).await?;
        let Some(credentials) = credentials else {
            return Ok(None);
        };
        Self::locked_credentials(transaction, provider_id, credentials)
            .await
            .map(Some)
    }

    async fn locked_credentials(
        mut transaction: Transaction<'static, Postgres>,
        provider_id: &str,
        mut credentials: ProviderCredentials,
    ) -> Result<(Transaction<'static, Postgres>, ProviderCredentials), ProxyError> {
        // Read after locking: a joined locking SELECT can mix a new credential with an old generation.
        credentials.login_generation =
            sqlx::query_scalar("SELECT login_generation FROM provider_instances WHERE id=$1")
                .bind(provider_id)
                .fetch_one(&mut *transaction)
                .await?;
        Ok((transaction, credentials))
    }

    pub async fn save_credentials(
        mut transaction: Transaction<'static, Postgres>,
        provider_id: &str,
        credentials: &ProviderCredentials,
        tokens_changed: bool,
    ) -> Result<(), ProxyError> {
        sqlx::query("UPDATE provider_credentials SET access_token=$2,refresh_token=$3,expires_at=$4,metadata=$5,updated_at=CASE WHEN $6 THEN now() ELSE updated_at END WHERE provider_id=$1")
            .bind(provider_id).bind(&credentials.access_token).bind(&credentials.refresh_token)
            .bind(credentials.expires_at).bind(&credentials.metadata).bind(tokens_changed)
            .execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn save_quota(
        &self,
        provider_id: &str,
        login_generation: i64,
        windows: &[QuotaWindow],
    ) -> Result<(), ProxyError> {
        if windows.is_empty() {
            return Ok(());
        }
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO provider_quota(provider_id,login_generation,window_key,observed_at,remaining_fraction,resets_at) ",
        );
        let mut ordered: Vec<_> = windows.iter().collect();
        ordered.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        query.push_values(ordered, |mut row, window| {
            row.push_bind(provider_id)
                .push_bind(login_generation)
                .push_bind(&window.key)
                .push_bind(window.observed_at)
                .push_bind(window.remaining_fraction)
                .push_bind(window.resets_at);
        });
        query.push(" ON CONFLICT(provider_id,window_key) DO UPDATE SET login_generation=EXCLUDED.login_generation,observed_at=EXCLUDED.observed_at,remaining_fraction=EXCLUDED.remaining_fraction,resets_at=EXCLUDED.resets_at WHERE provider_quota.login_generation < EXCLUDED.login_generation OR (provider_quota.login_generation=EXCLUDED.login_generation AND provider_quota.observed_at <= EXCLUDED.observed_at)");
        query.build().execute(&self.pool).await?;
        Ok(())
    }

    pub async fn reconcile_expired_requests(&self) -> Result<u64, ProxyError> {
        Ok(sqlx::query("UPDATE requests SET outcome='interrupted',error_kind='timeout',finished_at=now() WHERE outcome='running' AND deadline_at < now() - interval '30 seconds'")
            .execute(&self.pool).await?.rows_affected())
    }
}
