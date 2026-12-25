use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::PgStore;
use crate::core::{ErrorKind, ProviderKind, ProxyError, RoutingStrategy, UpstreamApi};

#[derive(Serialize, sqlx::FromRow)]
pub struct ManagedAccount {
    pub id: Uuid,
    pub email: String,
    pub label: String,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct PasswordAccount {
    #[sqlx(flatten)]
    pub account: ManagedAccount,
    pub password_hash: String,
    pub login_generation: i64,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct ManagedApiToken {
    pub id: Uuid,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct ManagedProvider {
    pub id: String,
    pub kind: ProviderKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<UpstreamApi>,
    pub label: String,
    pub enabled: bool,
    pub authenticated: bool,
    pub credentials_rejected: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageGranularity {
    Day,
    Hour,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct UsageBucket {
    pub start: DateTime<Utc>,
    pub request_count: i64,
    pub input_tokens: i64,
    pub cached_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfiguration {
    pub strategy: RoutingStrategy,
    pub routes: Vec<RouteConfiguration>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfiguration {
    pub model: String,
    pub provider_id: String,
    pub upstream_model: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct TokenMetrics {
    pub token_id: Uuid,
    pub request_count: i64,
    pub running_requests: i64,
    pub succeeded_requests: i64,
    pub failed_requests: i64,
    pub cancelled_requests: i64,
    pub timed_out_requests: i64,
    pub interrupted_requests: i64,
    pub input_tokens: i64,
    pub cached_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub missing_usage_requests: i64,
    pub mean_execution_latency_ms: Option<f64>,
    pub last_request_at: Option<DateTime<Utc>>,
}

fn write_error(error: sqlx::Error) -> ProxyError {
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation())
    {
        ProxyError::new(ErrorKind::Conflict, "Resource already exists")
    } else {
        error.into()
    }
}

impl PgStore {
    pub async fn create_account(
        &self,
        email: &str,
        password_hash: &str,
        label: &str,
        signup_digest: &[u8],
    ) -> Result<ManagedAccount, ProxyError> {
        let mut transaction = self.pool.begin().await?;
        let redeemed = sqlx::query("DELETE FROM signup_codes WHERE code_hash=$1")
            .bind(signup_digest)
            .execute(&mut *transaction)
            .await?;
        if redeemed.rows_affected() == 0 {
            return Err(ProxyError::new(
                ErrorKind::Unauthorized,
                "Invalid signup code",
            ));
        }
        let account = sqlx::query_as("INSERT INTO accounts(id,email,password_hash,label) VALUES ($1,$2,$3,$4) RETURNING id,email,label,created_at")
            .bind(Uuid::new_v4()).bind(email).bind(password_hash).bind(label)
            .fetch_one(&mut *transaction).await.map_err(write_error)?;
        transaction.commit().await?;
        Ok(account)
    }

    pub(crate) async fn password_account(
        &self,
        email: &str,
    ) -> Result<Option<PasswordAccount>, ProxyError> {
        Ok(sqlx::query_as("SELECT id,email,label,created_at,password_hash,login_generation FROM accounts WHERE email=$1 AND enabled AND password_hash IS NOT NULL")
            .bind(email).fetch_optional(&self.pool).await?)
    }

    pub(crate) async fn check_management_login(
        &self,
        account_id: Uuid,
        login_generation: i64,
    ) -> Result<(), ProxyError> {
        let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND login_generation=$2 AND enabled AND email IS NOT NULL)")
            .bind(account_id).bind(login_generation).fetch_one(&self.pool).await?;
        if !valid {
            return Err(ProxyError::new(
                ErrorKind::Unauthorized,
                "Invalid management login",
            ));
        }
        Ok(())
    }

    pub(crate) async fn revoke_management_logins(
        &self,
        account_id: Uuid,
    ) -> Result<(), ProxyError> {
        sqlx::query("UPDATE accounts SET login_generation=login_generation+1 WHERE id=$1")
            .bind(account_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn managed_account(&self, account_id: Uuid) -> Result<ManagedAccount, ProxyError> {
        sqlx::query_as(
            "SELECT id,email,label,created_at FROM accounts WHERE id=$1 AND email IS NOT NULL",
        )
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| ProxyError::new(ErrorKind::NotFound, "Account not found"))
    }

    pub async fn update_account_label(
        &self,
        account_id: Uuid,
        label: &str,
    ) -> Result<ManagedAccount, ProxyError> {
        sqlx::query_as("UPDATE accounts SET label=$2 WHERE id=$1 AND email IS NOT NULL RETURNING id,email,label,created_at")
            .bind(account_id).bind(label).fetch_optional(&self.pool).await?
            .ok_or_else(|| ProxyError::new(ErrorKind::NotFound, "Account not found"))
    }

    pub async fn api_tokens(&self, account_id: Uuid) -> Result<Vec<ManagedApiToken>, ProxyError> {
        Ok(sqlx::query_as("SELECT id,label,created_at,revoked_at FROM api_tokens WHERE account_id=$1 ORDER BY created_at,id")
            .bind(account_id).fetch_all(&self.pool).await?)
    }

    pub async fn create_api_token(
        &self,
        account_id: Uuid,
        label: &str,
        digest: &[u8],
    ) -> Result<ManagedApiToken, ProxyError> {
        Ok(sqlx::query_as("INSERT INTO api_tokens(id,account_id,label,token_hash) VALUES ($1,$2,$3,$4) RETURNING id,label,created_at,revoked_at")
            .bind(Uuid::new_v4()).bind(account_id).bind(label).bind(digest)
            .fetch_one(&self.pool).await?)
    }

    pub async fn revoke_api_token(&self, account_id: Uuid, id: Uuid) -> Result<(), ProxyError> {
        let result = sqlx::query("UPDATE api_tokens SET revoked_at=COALESCE(revoked_at,now()) WHERE id=$1 AND account_id=$2")
            .bind(id).bind(account_id).execute(&self.pool).await?;
        if result.rows_affected() == 0 {
            return Err(ProxyError::new(ErrorKind::NotFound, "API token not found"));
        }
        Ok(())
    }

    pub async fn token_metrics(
        &self,
        account_id: Uuid,
        id: Uuid,
    ) -> Result<TokenMetrics, ProxyError> {
        sqlx::query_as("SELECT t.id AS token_id,count(r.id) AS request_count,\
            count(r.id) FILTER (WHERE r.outcome='running') AS running_requests,\
            count(r.id) FILTER (WHERE r.outcome='succeeded') AS succeeded_requests,\
            count(r.id) FILTER (WHERE r.outcome='failed') AS failed_requests,\
            count(r.id) FILTER (WHERE r.outcome='cancelled') AS cancelled_requests,\
            count(r.id) FILTER (WHERE r.outcome='timed_out') AS timed_out_requests,\
            count(r.id) FILTER (WHERE r.outcome='interrupted') AS interrupted_requests,\
            COALESCE(sum(r.input_tokens),0)::bigint AS input_tokens,COALESCE(sum(r.cached_tokens),0)::bigint AS cached_tokens,\
            COALESCE(sum(r.output_tokens),0)::bigint AS output_tokens,COALESCE(sum(r.cost_usd),0) AS cost_usd,\
            count(r.id) FILTER (WHERE r.input_tokens IS NULL OR r.output_tokens IS NULL) AS missing_usage_requests,\
            avg(extract(epoch FROM (r.finished_at-r.started_at))*1000)::double precision AS mean_execution_latency_ms,\
            max(r.started_at) AS last_request_at \
            FROM api_tokens t LEFT JOIN requests r ON r.api_token_id=t.id AND r.account_id=t.account_id \
            WHERE t.id=$1 AND t.account_id=$2 GROUP BY t.id")
            .bind(id).bind(account_id).fetch_optional(&self.pool).await?
            .ok_or_else(|| ProxyError::new(ErrorKind::NotFound, "API token not found"))
    }

    /// Usage buckets in `time_zone` ending at the current bucket: 30 days or 48 hours.
    pub async fn usage_series(
        &self,
        account_id: Uuid,
        token_id: Option<Uuid>,
        provider_id: Option<&str>,
        upstream_model: Option<&str>,
        granularity: UsageGranularity,
        time_zone: &str,
    ) -> Result<Vec<UsageBucket>, ProxyError> {
        let (unit, count) = match granularity {
            UsageGranularity::Day => ("day", 30),
            UsageGranularity::Hour => ("hour", 48),
        };
        let buckets: Vec<UsageBucket> = sqlx::query_as("WITH series AS (\
                SELECT generate_series(date_subtract(current_bucket,($5-1)*('1 '||$3)::interval,$4),current_bucket,('1 '||$3)::interval,$4) AS start \
                FROM date_trunc($3,now(),$4) AS current_bucket\
            ), usage AS (\
                SELECT date_trunc($3,started_at,$4) AS start,count(*) AS request_count,\
                sum(input_tokens) AS input_tokens,sum(cached_tokens) AS cached_tokens,\
                sum(output_tokens) AS output_tokens,sum(cost_usd) AS cost_usd \
                FROM requests WHERE account_id=$1 AND ($2::uuid IS NULL OR api_token_id=$2) \
                AND ($6::text IS NULL OR provider_id=$6) AND ($7::text IS NULL OR upstream_model=$7) \
                AND started_at>=(SELECT min(start) FROM series) GROUP BY 1\
            ) \
            SELECT s.start,COALESCE(u.request_count,0) AS request_count,\
            COALESCE(u.input_tokens,0)::bigint AS input_tokens,COALESCE(u.cached_tokens,0)::bigint AS cached_tokens,\
            COALESCE(u.output_tokens,0)::bigint AS output_tokens,COALESCE(u.cost_usd,0) AS cost_usd \
            FROM series s LEFT JOIN usage u ON u.start=s.start \
            WHERE $2::uuid IS NULL OR EXISTS(SELECT 1 FROM api_tokens WHERE id=$2 AND account_id=$1) \
            ORDER BY s.start")
            .bind(account_id).bind(token_id).bind(unit).bind(time_zone).bind(count).bind(provider_id).bind(upstream_model)
            .fetch_all(&self.pool).await
            .map_err(|error| {
                // PostgreSQL validates the IANA zone name; an unknown one is invalid_parameter_value.
                if error.as_database_error().and_then(|error| error.code()).as_deref() == Some("22023") {
                    ProxyError::new(ErrorKind::InvalidRequest, "Invalid time zone")
                } else {
                    error.into()
                }
            })?;
        // The series is never empty, so no rows means the token is not the account's.
        if buckets.is_empty() {
            return Err(ProxyError::new(ErrorKind::NotFound, "API token not found"));
        }
        Ok(buckets)
    }

    pub async fn managed_providers(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<ManagedProvider>, ProxyError> {
        Ok(sqlx::query_as("SELECT p.id,p.kind,p.base_url,p.api,p.label,p.enabled,EXISTS(SELECT 1 FROM provider_credentials c WHERE c.provider_id=p.id) AS authenticated,p.rejected_login_generation IS NOT DISTINCT FROM p.login_generation AS credentials_rejected FROM provider_instances p WHERE p.account_id=$1 AND p.kind IS NOT NULL ORDER BY p.label,p.id")
            .bind(account_id).fetch_all(&self.pool).await?)
    }

    pub async fn owned_provider(
        &self,
        account_id: Uuid,
        id: &str,
    ) -> Result<ManagedProvider, ProxyError> {
        sqlx::query_as("SELECT p.id,p.kind,p.base_url,p.api,p.label,p.enabled,EXISTS(SELECT 1 FROM provider_credentials c WHERE c.provider_id=p.id) AS authenticated,p.rejected_login_generation IS NOT DISTINCT FROM p.login_generation AS credentials_rejected FROM provider_instances p WHERE p.id=$1 AND p.account_id=$2 AND p.kind IS NOT NULL")
            .bind(id).bind(account_id).fetch_optional(&self.pool).await?
            .ok_or_else(|| ProxyError::new(ErrorKind::NotFound, "Provider not found"))
    }

    pub async fn register_provider(
        &self,
        account_id: Uuid,
        kind: ProviderKind,
        label: &str,
        enabled: bool,
        endpoint: Option<(&str, UpstreamApi)>,
        api_key: Option<&str>,
    ) -> Result<ManagedProvider, ProxyError> {
        let (base_url, api) = endpoint.unzip();
        Ok(sqlx::query_as("WITH provider AS (INSERT INTO provider_instances(id,account_id,kind,label,enabled,base_url,api) VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING id,kind,base_url,api,label,enabled),credential AS (INSERT INTO provider_credentials(provider_id,access_token) SELECT id,$8::text FROM provider WHERE $8::text IS NOT NULL) SELECT *,$8::text IS NOT NULL AS authenticated,false AS credentials_rejected FROM provider")
            .bind(Uuid::new_v4().to_string()).bind(account_id).bind(kind).bind(label).bind(enabled)
            .bind(base_url).bind(api).bind(api_key)
            .fetch_one(&self.pool).await?)
    }

    pub async fn update_provider(
        &self,
        account_id: Uuid,
        id: &str,
        label: Option<&str>,
        enabled: Option<bool>,
        base_url: Option<&str>,
        api: Option<UpstreamApi>,
    ) -> Result<ManagedProvider, ProxyError> {
        // A rejection by the previous host says nothing about the key at a new one.
        let result = sqlx::query("UPDATE provider_instances SET label=COALESCE($3,label),enabled=COALESCE($4,enabled),base_url=COALESCE($5,base_url),api=COALESCE($6,api),rejected_login_generation=CASE WHEN $5<>base_url THEN NULL ELSE rejected_login_generation END WHERE id=$1 AND account_id=$2 AND kind IS NOT NULL")
            .bind(id).bind(account_id).bind(label).bind(enabled)
            .bind(base_url).bind(api).execute(&self.pool).await?;
        if result.rows_affected() == 0 {
            return Err(ProxyError::new(ErrorKind::NotFound, "Provider not found"));
        }
        self.owned_provider(account_id, id).await
    }

    pub async fn save_api_key(&self, id: &str, api_key: &str) -> Result<(), ProxyError> {
        // A new key is a new login, which clears any rejection of the previous key.
        sqlx::query("WITH login AS (UPDATE provider_instances SET login_generation=login_generation+1 WHERE id=$1) INSERT INTO provider_credentials(provider_id,access_token) VALUES ($1,$2) ON CONFLICT(provider_id) DO UPDATE SET access_token=EXCLUDED.access_token,updated_at=now()")
            .bind(id).bind(api_key).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn routing_configuration(
        &self,
        account_id: Uuid,
    ) -> Result<RoutingConfiguration, ProxyError> {
        let rows = sqlx::query("SELECT a.routing_strategy,m.model,m.provider_id,m.upstream_model,m.priority FROM accounts a LEFT JOIN (provider_models m JOIN provider_instances p ON p.id=m.provider_id) ON p.account_id=a.id WHERE a.id=$1 ORDER BY m.model,m.provider_id")
            .bind(account_id).fetch_all(&self.pool).await?;
        let strategy = rows
            .first()
            .ok_or_else(|| ProxyError::new(ErrorKind::NotFound, "Account not found"))?
            .try_get("routing_strategy")?;
        let mut routes = Vec::new();
        for row in rows {
            if let Some(model) = row.try_get::<Option<String>, _>("model")? {
                routes.push(RouteConfiguration {
                    model,
                    provider_id: row.try_get("provider_id")?,
                    upstream_model: row.try_get("upstream_model")?,
                    priority: row.try_get("priority")?,
                });
            }
        }
        Ok(RoutingConfiguration { strategy, routes })
    }

    pub async fn replace_routing(
        &self,
        account_id: Uuid,
        configuration: &RoutingConfiguration,
    ) -> Result<(), ProxyError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("UPDATE accounts SET routing_strategy=$2 WHERE id=$1")
            .bind(account_id)
            .bind(configuration.strategy)
            .execute(&mut *transaction)
            .await?;
        let provider_ids = configuration
            .routes
            .iter()
            .map(|route| route.provider_id.as_str())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let owned: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_instances WHERE account_id=$1 AND id=ANY($2) AND kind IS NOT NULL")
            .bind(account_id).bind(&provider_ids).fetch_one(&mut *transaction).await?;
        if owned != provider_ids.len() as i64 {
            return Err(ProxyError::new(ErrorKind::NotFound, "Provider not found"));
        }
        sqlx::query("DELETE FROM provider_models m USING provider_instances p WHERE m.provider_id=p.id AND p.account_id=$1")
            .bind(account_id).execute(&mut *transaction).await?;
        if !configuration.routes.is_empty() {
            let mut query = QueryBuilder::<Postgres>::new(
                "INSERT INTO provider_models(provider_id,model,upstream_model,priority) ",
            );
            query.push_values(&configuration.routes, |mut row, route| {
                row.push_bind(&route.provider_id)
                    .push_bind(&route.model)
                    .push_bind(&route.upstream_model)
                    .push_bind(route.priority);
            });
            query
                .build()
                .execute(&mut *transaction)
                .await
                .map_err(write_error)?;
        }
        transaction.commit().await?;
        Ok(())
    }
}
