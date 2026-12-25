use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use futures_util::{Stream, StreamExt, future::BoxFuture};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

pub use crate::store::{ProviderState, QuotaWindow};
use crate::{
    core::{
        ErrorKind, EventStream, ImageRequest, InferenceRequest, Principal, Provider, ProviderEvent,
        ProviderKind, ProxyError, RoutingContext, RoutingStrategy, ServerToolCall, WebAction,
    },
    metrics::{Metrics, Stage},
    store::{NewRequest, PgStore},
};

pub use crate::core::Route;

pub trait RoutingPolicy: Send + Sync {
    fn select(
        &self,
        model: &str,
        context: &RoutingContext,
        routes: &[Route],
        states: &[ProviderState],
    ) -> Result<usize, ProxyError>;
}

pub struct ConfiguredPolicy;

impl RoutingPolicy for ConfiguredPolicy {
    fn select(
        &self,
        model: &str,
        context: &RoutingContext,
        routes: &[Route],
        states: &[ProviderState],
    ) -> Result<usize, ProxyError> {
        let now = Utc::now();
        let mut model_exists = false;
        let mut rejected = false;
        let mut selected: Option<(usize, &ProviderState)> = None;
        for (index, route) in routes
            .iter()
            .enumerate()
            .filter(|(_, route)| route.model == model)
        {
            model_exists = true;
            if let Some(state) = states
                .iter()
                .find(|state| state.provider_id == route.provider_id)
            {
                rejected |= state.credentials_rejected;
                let exhausted = state.credentials_rejected
                    || state.quota.iter().any(|window| {
                        window.remaining_fraction <= 0.0
                            && now.signed_duration_since(window.observed_at)
                                < chrono::Duration::minutes(5)
                            && window.resets_at.is_none_or(|reset| reset > now)
                    });
                if !exhausted
                    && selected.is_none_or(|(previous_index, previous)| match context.strategy {
                        RoutingStrategy::LeastUsed => {
                            (state.accumulated_tokens, &state.provider_id, index)
                                < (
                                    previous.accumulated_tokens,
                                    &previous.provider_id,
                                    previous_index,
                                )
                        }
                        RoutingStrategy::Priority => {
                            (route.priority, &state.provider_id, index)
                                < (
                                    routes[previous_index].priority,
                                    &previous.provider_id,
                                    previous_index,
                                )
                        }
                    })
                {
                    selected = Some((index, state));
                }
            }
        }
        selected.map(|(index, _)| index).ok_or_else(|| {
            if rejected {
                ProxyError::new(
                    ErrorKind::CredentialsRejected,
                    "Provider credentials were rejected; sign in again",
                )
            } else if model_exists {
                ProxyError::new(ErrorKind::QuotaExceeded, "No provider has available quota")
            } else {
                ProxyError::new(ErrorKind::ModelNotFound, "Unknown model")
            }
        })
    }
}

pub struct GatewayStream {
    pub request_id: Uuid,
    pub created_at: DateTime<Utc>,
    receiver: mpsc::Receiver<Result<ProviderEvent, ProxyError>>,
    acceptance: oneshot::Receiver<()>,
    cancellation: CancellationToken,
}

impl GatewayStream {
    /// Resolves once the provider accepts the request, before it produces any output.
    pub async fn accepted(&mut self) -> Result<(), ProxyError> {
        if (&mut self.acceptance).await.is_ok() {
            return Ok(());
        }
        // The lifecycle task dropped the signal, so its terminal error is the only item left.
        Err(self.next().await.and_then(Result::err).unwrap_or_else(|| {
            ProxyError::new(ErrorKind::Upstream, "Upstream ended before completion")
        }))
    }
}

impl Stream for GatewayStream {
    type Item = Result<ProviderEvent, ProxyError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for GatewayStream {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

pub struct Gateway {
    store: PgStore,
    providers: Arc<HashMap<ProviderKind, Arc<dyn Provider>>>,
    policy: Arc<dyn RoutingPolicy>,
    metrics: Arc<Metrics>,
    concurrency: Arc<Semaphore>,
    timeout: Duration,
    tasks: TaskTracker,
}

impl Gateway {
    pub fn new(
        store: PgStore,
        providers: HashMap<ProviderKind, Arc<dyn Provider>>,
        policy: Arc<dyn RoutingPolicy>,
        metrics: Arc<Metrics>,
        max_concurrent: usize,
        timeout: Duration,
    ) -> Self {
        Self {
            store,
            providers: Arc::new(providers),
            policy,
            metrics,
            concurrency: Arc::new(Semaphore::new(max_concurrent)),
            timeout,
            tasks: TaskTracker::new(),
        }
    }

    pub async fn execute(
        &self,
        principal: Principal,
        mut request: InferenceRequest,
        started: Instant,
    ) -> Result<GatewayStream, ProxyError> {
        let model = std::mem::take(&mut request.model);
        self.run(
            principal,
            model,
            request,
            started,
            |provider, provider_id, upstream_model, mut request, cancellation| {
                Box::pin(async move {
                    request.model = upstream_model;
                    provider.infer(&provider_id, request, cancellation).await
                })
            },
        )
        .await
    }

    pub async fn generate_image(
        &self,
        principal: Principal,
        mut request: ImageRequest,
        started: Instant,
    ) -> Result<GatewayStream, ProxyError> {
        let model = std::mem::take(&mut request.model);
        self.run(
            principal,
            model,
            request,
            started,
            |provider, provider_id, upstream_model, mut request, cancellation| {
                Box::pin(async move {
                    request.model = upstream_model;
                    provider
                        .generate_image(&provider_id, request, cancellation)
                        .await
                })
            },
        )
        .await
    }

    async fn run<R: Clone + Send + 'static>(
        &self,
        principal: Principal,
        model: String,
        request: R,
        started: Instant,
        call: impl Fn(
            Arc<dyn Provider>,
            String,
            String,
            R,
            CancellationToken,
        ) -> BoxFuture<'static, Result<EventStream, ProxyError>>
        + Send
        + Sync
        + 'static,
    ) -> Result<GatewayStream, ProxyError> {
        let permit = self.concurrency.clone().try_acquire_owned().map_err(|_| {
            ProxyError::new(ErrorKind::Unavailable, "Proxy concurrency limit reached")
        })?;
        let routing_timer = self.metrics.time_stage(Stage::Routing);
        let (states, (context, mut routes)) = tokio::try_join!(
            self.store.provider_states(principal.account_id),
            self.store.routing_snapshot(principal.account_id, &model),
        )?;
        let selected = self.policy.select(&model, &context, &routes, &states)?;
        let mut route = routes.swap_remove(selected);
        drop(routing_timer);
        let mut provider = self
            .providers
            .get(&route.provider_kind)
            .ok_or_else(|| ProxyError::new(ErrorKind::Unavailable, "Provider unavailable"))?
            .clone();
        let created_at = Utc::now();
        let request_id = Uuid::new_v4();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let token_id = principal.token_id;
        self.store
            .begin_request(NewRequest {
                id: request_id,
                account_id: principal.account_id,
                token_id,
                requested_model: &model,
                provider_id: &route.provider_id,
                upstream_model: &route.upstream_model,
                started_at: created_at,
                deadline_at: created_at + self.timeout,
            })
            .await?;
        let store = self.store.clone();
        let metrics = self.metrics.clone();
        let providers = self.providers.clone();
        let policy = self.policy.clone();
        let (sender, receiver) = mpsc::channel(16);
        let (accepted, acceptance) = oneshot::channel();
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        metrics.started(&route.provider_id, token_id);
        self.tasks.spawn(async move {
            let _permit = permit;
            let mut usage = None;
            let mut output_bytes = 0usize;
            let mut first_text = false;
            let result = async {
                let cancelled = task_cancellation.cancelled();
                let timed_out = tokio::time::sleep_until(deadline);
                tokio::pin!(cancelled, timed_out);
                let preparation_timer = metrics.time_stage(Stage::ProviderSetup);
                let mut request = Some(request);
                let mut stream = loop {
                    // Clone only while another route could still receive the request.
                    let attempt = if routes.is_empty() { request.take() } else { request.clone() };
                    let result = tokio::select! {
                        biased;
                        _ = &mut cancelled => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
                        _ = &mut timed_out => return Err(ProxyError::new(ErrorKind::Timeout, "Request timed out")),
                        result = call(provider.clone(), route.provider_id.clone(), route.upstream_model.clone(), attempt.expect("request is kept while routes remain"), task_cancellation.clone()) => result,
                    };
                    let error = match result {
                        Ok(stream) => break stream,
                        Err(error) => error,
                    };
                    tracing::warn!(
                        %request_id,
                        provider_id = %route.provider_id,
                        provider_label = %route.provider_label,
                        provider_kind = ?route.provider_kind,
                        upstream_model = %route.upstream_model,
                        error_kind = error.kind.as_str(),
                        error = %error,
                        upstream_status = error.upstream.as_ref().map(|upstream| upstream.status),
                        upstream_body = error.upstream.as_ref().map(|upstream| upstream.body.as_str()),
                        "Provider request failed"
                    );
                    if !matches!(error.kind, ErrorKind::QuotaExceeded | ErrorKind::CredentialsRejected) {
                        return Err(error);
                    }
                    if matches!(error.kind, ErrorKind::CredentialsRejected)
                        && let Some(state) = states.iter().find(|state| state.provider_id == route.provider_id)
                    {
                        store.reject_credentials(&route.provider_id, state.login_generation).await?;
                    }
                    // Quota and credentials are shared by every model of a provider.
                    routes.retain(|candidate| candidate.provider_id != route.provider_id);
                    let Ok(next) = policy.select(&model, &context, &routes, &states) else { return Err(error) };
                    let next = routes.swap_remove(next);
                    let next_provider = providers.get(&next.provider_kind).ok_or_else(|| ProxyError::new(ErrorKind::Unavailable, "Provider unavailable"))?.clone();
                    if matches!(error.kind, ErrorKind::QuotaExceeded)
                        && let Some(state) = states.iter().find(|state| state.provider_id == route.provider_id)
                    {
                        // The policy skips the provider while this observation is fresh, so later requests do not retry it.
                        store.save_quota(&route.provider_id, state.login_generation, &[QuotaWindow { key: "quota_exceeded".into(), observed_at: Utc::now(), remaining_fraction: 0.0, resets_at: None }]).await?;
                    }
                    store.reroute_request(request_id, &next.provider_id, &next.upstream_model).await?;
                    tracing::warn!(%request_id, from = %route.provider_id, to = %next.provider_id, to_label = %next.provider_label, error_kind = error.kind.as_str(), "Rerouting request");
                    metrics.finished(&route.provider_id, token_id, "failed", started.elapsed(), None);
                    metrics.started(&next.provider_id, token_id);
                    route = next;
                    provider = next_provider;
                };
                drop(preparation_timer);
                let _ = accepted.send(());
                loop {
                    let event = tokio::select! {
                        biased;
                        _ = &mut cancelled => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
                        _ = &mut timed_out => return Err(ProxyError::new(ErrorKind::Timeout, "Request timed out")),
                        event = stream.next() => event.ok_or_else(|| ProxyError::new(ErrorKind::Upstream, "Upstream ended before completion"))??,
                    };
                    match &event {
                        ProviderEvent::Finished(_) => return Ok(event),
                        ProviderEvent::Usage(value) => {
                            if value.input_tokens > i64::MAX as u64 || value.cached_tokens > i64::MAX as u64 || value.output_tokens > i64::MAX as u64 {
                                return Err(ProxyError::new(ErrorKind::Upstream, "Invalid upstream token count"));
                            }
                            if value.cost_usd.is_some_and(|cost| !cost.is_finite() || cost < 0.0) {
                                return Err(ProxyError::new(ErrorKind::Upstream, "Invalid upstream cost"));
                            }
                            usage = Some(*value);
                        }
                        ProviderEvent::ToolCallDelta { id, name, arguments, .. } => {
                            output_bytes = output_bytes.saturating_add(arguments.len())
                                .saturating_add(id.as_ref().map_or(0, String::len))
                                .saturating_add(name.as_ref().map_or(0, String::len));
                        }
                        ProviderEvent::ServerTool { id, call, .. } => {
                            output_bytes = output_bytes.saturating_add(id.len()).saturating_add(match call {
                                ServerToolCall::WebSearch(None) | ServerToolCall::CodeInterpreter { code: None } => 0,
                                ServerToolCall::WebSearch(Some(WebAction::Search { query })) => query.len(),
                                ServerToolCall::WebSearch(Some(WebAction::OpenPage { url })) => url.len(),
                                ServerToolCall::WebSearch(Some(WebAction::FindInPage { url, pattern })) => url.len().saturating_add(pattern.len()),
                                ServerToolCall::CodeInterpreter { code: Some(code) } => code.len(),
                            });
                        }
                        ProviderEvent::Citation { url, title, .. } => {
                            output_bytes = output_bytes.saturating_add(url.len()).saturating_add(title.len());
                        }
                        // Providers bound image payloads themselves; the limit below covers text output.
                        ProviderEvent::Image(_) => {}
                        ProviderEvent::TextDelta(text) => {
                            if !first_text && !text.is_empty() {
                                metrics.observe_stage(Stage::FirstText, started.elapsed());
                                first_text = true;
                            }
                            output_bytes = output_bytes.saturating_add(text.len());
                        }
                    }
                    if output_bytes > 8 * 1024 * 1024 {
                        return Err(ProxyError::new(ErrorKind::Upstream, "Upstream output exceeded limit"));
                    }
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")),
                        _ = &mut timed_out => return Err(ProxyError::new(ErrorKind::Timeout, "Request timed out")),
                        sent = sender.send(Ok(event)) => {
                            if sent.is_err() { return Err(ProxyError::new(ErrorKind::Cancelled, "Request cancelled")); }
                        }
                    }
                }
            }.await;
            task_cancellation.cancel();
            let outcome = match &result {
                Ok(_) => "succeeded",
                Err(error) => match error.kind {
                    ErrorKind::Cancelled => "cancelled",
                    ErrorKind::Timeout => "timed_out",
                    _ => "failed",
                },
            };
            let saved = tokio::time::timeout(
                Duration::from_secs(5),
                store.finish_request(
                    request_id,
                    outcome,
                    result.as_ref().err().map(|e| e.kind),
                    usage.as_ref(),
                ),
            )
            .await;
            let final_result = match saved {
                Ok(Ok(())) => result,
                _ => {
                    tracing::error!(%request_id, "Request finalization failed; reconciliation required");
                    Err(ProxyError::new(
                        ErrorKind::Persistence,
                        "Request accounting could not be saved",
                    ))
                }
            };
            let metric_outcome = if matches!(&final_result, Err(error) if matches!(error.kind, ErrorKind::Persistence))
            {
                "failed"
            } else {
                outcome
            };
            metrics.finished(
                &route.provider_id,
                token_id,
                metric_outcome,
                started.elapsed(),
                usage.as_ref(),
            );
            // A stalled reader cannot retain a completed lifecycle task indefinitely.
            let _ = tokio::time::timeout(Duration::from_secs(1), sender.send(final_result)).await;
        });
        Ok(GatewayStream {
            request_id,
            created_at,
            receiver,
            acceptance,
            cancellation,
        })
    }

    pub async fn shutdown(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        for provider in self.providers.values() {
            provider.shutdown().await;
        }
    }
}
