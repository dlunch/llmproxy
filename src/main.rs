use std::{collections::HashMap, process::ExitCode, sync::Arc, time::Duration};

use llmproxy::{
    api::{ApiState, router},
    config::Config,
    core::{Provider, ProviderKind},
    gateway::{ConfiguredPolicy, Gateway},
    management::{ManagementJwt, ManagementState, oauth::OAuthManager},
    metrics::Metrics,
    network::PublicResolver,
    providers::{
        anthropic::AnthropicProvider,
        claude::{ClaudeAuth, ClaudeProvider},
        codex::CodexAuth,
        maintain_credentials,
        openai::{OpenAiAuth, OpenAiProvider},
        openai_compatible::OpenAiCompatibleProvider,
    },
    store::PgStore,
};
use sqlx::postgres::PgPoolOptions;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let (writer, logs) = llmproxy::logging::writer(std::io::stdout());
    tracing_subscriber::fmt()
        .json()
        .with_writer(writer)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("llmproxy=info")),
        )
        .init();
    let exit = if let Err(error) = run().await {
        tracing::error!(error = %error, "LLM proxy stopped");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    if let Err(error) = logs.finish() {
        eprintln!("Cannot flush LLM proxy logs: {error}");
        return ExitCode::FAILURE;
    }
    exit
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var_os("LLMPROXY_CONFIG").unwrap_or_else(|| "config.toml".into());
    let config: Config = toml::from_str(&std::fs::read_to_string(path)?)?;
    config.validate()?;
    let jwt = ManagementJwt::new(
        std::env::var("MANAGEMENT_JWT_SECRET")
            .map_err(|_| "MANAGEMENT_JWT_SECRET is required")?
            .as_bytes(),
    )?;
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required")?;
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&database_url)
        .await
        .map_err(|_| "Cannot connect to PostgreSQL")?;
    let store = PgStore::new(pool);
    store.migrate().await?;
    store.reconcile_expired_requests().await?;
    let client_builder = || {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(config.request_timeout_seconds))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("llmproxy/", env!("CARGO_PKG_VERSION")))
    };
    let client = client_builder().build()?;
    // Account holders choose these hosts, so they must not reach the server's own network.
    let public_client = client_builder().dns_resolver(PublicResolver).build()?;
    let metrics = Arc::new(Metrics::default());
    let codex_auth = CodexAuth::new(client.clone(), "https://auth.openai.com".into());
    let claude_auth = ClaudeAuth::new(
        client.clone(),
        "https://platform.claude.com/v1/oauth/token".into(),
    );
    let oauth = Arc::new(OAuthManager::new(
        store.clone(),
        codex_auth.clone(),
        claude_auth.clone(),
    ));
    let providers = HashMap::<ProviderKind, Arc<dyn Provider>>::from([
        (
            ProviderKind::Codex,
            Arc::new(OpenAiProvider::new(
                store.clone(),
                client.clone(),
                OpenAiAuth::Codex(codex_auth),
                "https://chatgpt.com/backend-api/codex",
                metrics.clone(),
            )) as Arc<dyn Provider>,
        ),
        (
            ProviderKind::OpenAi,
            Arc::new(OpenAiProvider::new(
                store.clone(),
                client.clone(),
                OpenAiAuth::ApiKey,
                "https://api.openai.com/v1",
                metrics.clone(),
            )) as Arc<dyn Provider>,
        ),
        (
            ProviderKind::OpenAiCompatible,
            Arc::new(OpenAiCompatibleProvider::new(
                store.clone(),
                public_client,
                metrics.clone(),
            )) as Arc<dyn Provider>,
        ),
        (
            ProviderKind::Claude,
            Arc::new(ClaudeProvider::new(
                config.claude_executable,
                store.clone(),
                claude_auth,
                metrics.clone(),
            )) as Arc<dyn Provider>,
        ),
        (
            ProviderKind::Anthropic,
            Arc::new(AnthropicProvider::new(
                store.clone(),
                client.clone(),
                "https://api.anthropic.com/v1/messages".into(),
                metrics.clone(),
            )) as Arc<dyn Provider>,
        ),
    ]);
    let maintenance_providers = providers.clone();
    let gateway = Arc::new(Gateway::new(
        store.clone(),
        providers,
        Arc::new(ConfiguredPolicy),
        metrics.clone(),
        config.max_concurrent_requests,
        Duration::from_secs(config.request_timeout_seconds),
    ));
    let app = router(ApiState {
        gateway: gateway.clone(),
        store: store.clone(),
        metrics,
    })
    .merge(llmproxy::management::router(
        ManagementState::new(store.clone(), oauth.clone(), config.cookie_secure, jwt),
        config
            .dashboard_origin
            .as_deref()
            .map(str::parse)
            .transpose()?,
    ));
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let maintenance_stop = CancellationToken::new();
    let maintenance = tokio::spawn(maintain_credentials(
        store.clone(),
        maintenance_providers,
        maintenance_stop.clone(),
    ));
    let reconciliation = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            if let Err(error) = store.reconcile_expired_requests().await {
                tracing::error!(
                    error_kind = error.kind.as_str(),
                    "Request reconciliation failed"
                );
            }
            if let Err(error) = store.cleanup_expired_provider_logins().await {
                tracing::error!(
                    error_kind = error.kind.as_str(),
                    "Provider login cleanup failed"
                );
            }
        }
    });
    let shutdown_maintenance = maintenance_stop.clone();
    tracing::info!(listen=%config.listen, "LLM proxy started");
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("SIGTERM handler");
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            shutdown_maintenance.cancel();
            tracing::info!("LLM proxy shutting down");
        })
        .await;
    maintenance_stop.cancel();
    let maintenance_result = maintenance.await;
    oauth.shutdown().await;
    gateway.shutdown().await;
    reconciliation.abort();
    let _ = reconciliation.await;
    maintenance_result?;
    result?;
    Ok(())
}
