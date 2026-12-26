use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use llmproxy::{
    api::{ApiState, router},
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, ImageRequest, InferenceRequest,
        Message, Provider, ProviderEvent, ProxyError, Role, ServerToolCall, ServerToolStatus, Tool,
        ToolChoice, Usage, WebAction,
    },
    gateway::{ConfiguredPolicy, Gateway},
    metrics::Metrics,
    store::PgStore,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

struct FakeProvider {
    observed: Arc<Mutex<Vec<Vec<String>>>>,
}

struct TextOnlyProvider;

#[async_trait]
impl Provider for TextOnlyProvider {
    async fn infer(
        &self,
        _: &str,
        _: InferenceRequest,
        _: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        unreachable!("only image requests are routed here")
    }
}

#[async_trait]
impl Provider for FakeProvider {
    async fn generate_image(
        &self,
        _: &str,
        request: ImageRequest,
        _: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ProviderEvent::Usage(Usage {
                input_tokens: 5,
                output_tokens: 2,
                ..Usage::default()
            })),
            Ok(ProviderEvent::Image(format!(
                "{}:{}:{}:{}",
                request.model,
                request.prompt,
                request.size.unwrap(),
                request.images.iter().map(String::len).sum::<usize>()
            ))),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ])))
    }

    async fn infer(
        &self,
        _: &str,
        request: InferenceRequest,
        _: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let has_text = |message: &Message, expected: &str| matches!(message.content.as_slice(), [ContentPart { content: Content::Text(text), .. }] if text == expected);
        if request
            .messages
            .iter()
            .any(|message| has_text(message, "setup error"))
        {
            return Err(ProxyError::new(
                ErrorKind::InvalidRequest,
                "Unrepresentable conversation",
            ));
        }
        if request
            .messages
            .iter()
            .any(|message| has_text(message, "timed text"))
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
            return Ok(Box::pin(async_stream::stream! {
                yield Ok(ProviderEvent::TextDelta(String::new()));
                yield Ok(ProviderEvent::Usage(Usage { input_tokens: 1, output_tokens: 1, ..Usage::default() }));
                tokio::time::sleep(Duration::from_millis(40)).await;
                yield Ok(ProviderEvent::TextDelta("actual text".into()));
                yield Ok(ProviderEvent::Finished(FinishReason::Stop));
            }));
        }
        let tool_call = request
            .messages
            .iter()
            .any(|message| has_text(message, "call tool"))
            && !request
                .messages
                .iter()
                .any(|message| matches!(message.role, Role::Tool));
        let search = request
            .messages
            .last()
            .is_some_and(|message| has_text(message, "search"));
        for message in &request.messages {
            if matches!(message.role, Role::Tool) {
                assert_eq!(message.tool_call_id.as_deref(), Some("call_weather"));
            }
        }
        if tool_call {
            assert!(request.tools.iter().any(|tool| matches!(tool,Tool::Function(function) if function.name == "weather" && function.parameters["type"] == "object")));
            assert!(matches!(
                request.tool_choice,
                ToolChoice::Required | ToolChoice::Function(_)
            ));
        }
        if search {
            assert!(matches!(request.tools.as_slice(), [Tool::WebSearch]));
            assert!(matches!(request.tool_choice, ToolChoice::Auto));
        }
        if request
            .messages
            .last()
            .is_some_and(|message| has_text(message, "interpret"))
        {
            // Duplicate and unsupported hosted tools are dropped.
            assert!(matches!(request.tools.as_slice(), [Tool::CodeInterpreter]));
            return Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(ProviderEvent::ServerTool {
                    id: "ci_1".into(),
                    call: ServerToolCall::CodeInterpreter { code: None },
                    status: ServerToolStatus::InProgress,
                }),
                Ok(ProviderEvent::ServerTool {
                    id: "ci_1".into(),
                    call: ServerToolCall::CodeInterpreter {
                        code: Some("print(1)".into()),
                    },
                    status: ServerToolStatus::Running,
                }),
                Ok(ProviderEvent::ServerTool {
                    id: "ci_1".into(),
                    call: ServerToolCall::CodeInterpreter { code: None },
                    status: ServerToolStatus::Completed,
                }),
                Ok(ProviderEvent::TextDelta("1".into())),
                Ok(ProviderEvent::Finished(FinishReason::Stop)),
            ])));
        }
        let fail = request
            .messages
            .iter()
            .any(|message| has_text(message, "fail"));
        let benchmark = request
            .messages
            .last()
            .is_some_and(|message| has_text(message, "benchmark"));
        let silent = request
            .messages
            .last()
            .is_some_and(|message| has_text(message, "silent"));
        let changed_call = request
            .messages
            .last()
            .is_some_and(|message| has_text(message, "changed call"));
        self.observed.lock().unwrap().push(
            request
                .messages
                .into_iter()
                .map(|message| {
                    format!(
                        "{}:{}",
                        match message.role {
                            Role::System => "system",
                            Role::Developer => "developer",
                            Role::User => "user",
                            Role::Assistant => "assistant",
                            Role::Tool => "tool",
                        },
                        message
                            .content
                            .into_iter()
                            .map(|part| {
                                let content = match part.content {
                                    Content::Text(text) => text,
                                    Content::Image(url) => format!("[image:{}]", url.len()),
                                };
                                match part.cache_control {
                                    Some(cache_control) => {
                                        format!("{content}[cache:{cache_control}]")
                                    }
                                    None => content,
                                }
                            })
                            .collect::<String>()
                    )
                })
                .chain(
                    request
                        .cache_control
                        .map(|value| format!("cache_control:{value}")),
                )
                .chain(
                    request
                        .prompt_cache_key
                        .map(|key| format!("prompt_cache_key:{key}")),
                )
                .collect(),
        );
        if silent {
            return Ok(Box::pin(futures_util::stream::pending()));
        }
        if benchmark {
            return Ok(Box::pin(futures_util::stream::iter(
                (0..2048)
                    .map(|_| Ok(ProviderEvent::TextDelta("x".repeat(64))))
                    .chain([Ok(ProviderEvent::Finished(FinishReason::Stop))]),
            )));
        }
        if changed_call {
            return Ok(Box::pin(futures_util::stream::iter([
                Ok(ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("weather".into()),
                    arguments: "{".into(),
                }),
                Ok(ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_2".into()),
                    name: None,
                    arguments: "}".into(),
                }),
                Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
            ])));
        }
        if tool_call {
            return Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_weather".into()),
                    name: Some("weather".into()),
                    arguments: "{\"city\":".into(),
                }),
                Ok(ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    arguments: "\"Seoul\"}".into(),
                }),
                Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
            ])));
        }
        if search {
            return Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(ProviderEvent::ServerTool {
                    id: "ws_1".into(),
                    call: ServerToolCall::WebSearch(None),
                    status: ServerToolStatus::InProgress,
                }),
                Ok(ProviderEvent::ServerTool {
                    id: "ws_1".into(),
                    call: ServerToolCall::WebSearch(Some(WebAction::Search {
                        query: "weather".into(),
                    })),
                    status: ServerToolStatus::Running,
                }),
                Ok(ProviderEvent::ServerTool {
                    id: "ws_1".into(),
                    call: ServerToolCall::WebSearch(None),
                    status: ServerToolStatus::Completed,
                }),
                Ok(ProviderEvent::TextDelta("Sunny".into())),
                Ok(ProviderEvent::Citation {
                    url: "https://example.com/weather".into(),
                    title: "Weather".into(),
                    start_index: 0,
                    end_index: 5,
                }),
                Ok(ProviderEvent::Finished(FinishReason::Stop)),
            ])));
        }
        Ok(Box::pin(futures_util::stream::iter(vec![
            Ok(ProviderEvent::TextDelta("hello ".into())),
            Ok(ProviderEvent::TextDelta("world".into())),
            Ok(ProviderEvent::Usage(Usage {
                input_tokens: 5,
                cached_tokens: 3,
                output_tokens: 2,
                cost_usd: None,
            })),
            if fail {
                Err(ProxyError::new(
                    ErrorKind::Upstream,
                    "Controlled provider failure",
                ))
            } else {
                Ok(ProviderEvent::Finished(
                    if request.max_output_tokens == Some(1) {
                        FinishReason::Length
                    } else {
                        FinishReason::Stop
                    },
                ))
            },
        ])))
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn latency_metrics_include_database_waits_and_first_nonempty_text() {
    let fixture = Fixture::new().await;
    for (table, endpoint, body) in [
        (
            "api_tokens",
            "/v1/chat/completions",
            json!({"model":"test","messages":[{"role":"user","content":"timed text"}],"stream":true}),
        ),
        (
            "provider_models",
            "/v1/responses",
            json!({"model":"test","input":"timed text","stream":true}),
        ),
    ] {
        let mut lock = fixture.pool.begin().await.unwrap();
        sqlx::query(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
            .execute(&mut *lock)
            .await
            .unwrap();
        let ((status, response), ()) = tokio::join!(fixture.post(endpoint, body), async {
            tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_locks WHERE relation=$1::regclass AND NOT granted)")
                            .bind(table).fetch_one(&fixture.pool).await.unwrap();
                        if waiting { break; }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }).await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            lock.commit().await.unwrap();
        });
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(response.contains("actual text"));
    }
    let metrics = fixture.metrics.render().unwrap();
    let value = |name: &str| -> f64 {
        metrics
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|tail| tail.strip_prefix(' '))
            })
            .unwrap_or_else(|| panic!("Missing {name}: {metrics}"))
            .parse()
            .unwrap()
    };
    for stage in ["authentication", "routing", "provider_setup", "first_text"] {
        assert_eq!(
            value(&format!(
                "llmproxy_stage_duration_seconds_count{{stage=\"{stage}\"}}"
            )),
            2.0
        );
    }
    assert!(value("llmproxy_stage_duration_seconds_sum{stage=\"authentication\"}") >= 0.08);
    assert!(value("llmproxy_stage_duration_seconds_sum{stage=\"routing\"}") >= 0.08);
    assert!(value("llmproxy_stage_duration_seconds_sum{stage=\"provider_setup\"}") >= 0.06);
    let first_text = value("llmproxy_stage_duration_seconds_sum{stage=\"first_text\"}");
    assert!(first_text >= 0.30, "{metrics}");
    let total_duration: f64 = metrics
        .lines()
        .find(|line| line.starts_with("llmproxy_request_duration_seconds_sum{"))
        .unwrap()
        .rsplit_once(' ')
        .unwrap()
        .1
        .parse()
        .unwrap();
    assert!(total_duration >= first_text);
    assert_eq!(
        value("llmproxy_stage_duration_seconds_bucket{le=\"0.025\",stage=\"provider_setup\"}"),
        0.0
    );

    assert_eq!(
        fixture
            .post(
                "/v1/responses",
                json!({"model":"test","input":"setup error"})
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(fixture.post("/v1/responses", json!({"model":"test","input":"call tool","tools":[{"type":"function","name":"weather","parameters":{"type":"object"}}],"tool_choice":"required"})).await.0, StatusCode::OK);
    assert_eq!(
        fixture
            .post_response(
                "/v1/responses",
                json!({"model":"test","input":"hi"}),
                Some("Bearer invalid")
            )
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let metrics = fixture.metrics.render().unwrap();
    assert!(
        metrics.contains("llmproxy_stage_duration_seconds_count{stage=\"authentication\"} 5"),
        "{metrics}"
    );
    assert!(
        metrics.contains("llmproxy_stage_duration_seconds_count{stage=\"provider_setup\"} 4"),
        "{metrics}"
    );
    assert!(
        metrics.contains("llmproxy_stage_duration_seconds_count{stage=\"first_text\"} 2"),
        "{metrics}"
    );
    fixture.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual release latency benchmark; requires TEST_DATABASE_URL"]
async fn proxy_latency_benchmark() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let (writer, drain) = llmproxy::logging::writer(log.reopen().unwrap());
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(writer)
            .with_env_filter(tracing_subscriber::EnvFilter::new("llmproxy=info"))
            .finish(),
    )
    .unwrap();
    for (history, large) in [(0, false), (0, true), (100_000, false)] {
        let fixture = Fixture::new().await;
        for _ in 0..history / 250 {
            sqlx::query("INSERT INTO requests(id,account_id,api_token_id,requested_model,provider_id,upstream_model,started_at,deadline_at,finished_at,outcome,input_tokens,output_tokens) SELECT gen_random_uuid(),$1,$2,'test',p.id,'upstream-test',now()-interval '1 day',now()-interval '1 day',now()-interval '1 day','succeeded',100+g,50+g FROM provider_instances p CROSS JOIN generate_series(1,250) g WHERE p.account_id=$1")
                .bind(fixture.account_id).bind(fixture.token_id).execute(&fixture.pool).await.unwrap();
        }
        sqlx::query("ANALYZE requests")
            .execute(&fixture.pool)
            .await
            .unwrap();
        for concurrency in [1, 4] {
            for (endpoint, streaming) in [
                ("/v1/chat/completions", false),
                ("/v1/chat/completions", true),
                ("/v1/responses", false),
                ("/v1/responses", true),
            ] {
                let input = if large {
                    "a".repeat(128 * 1024)
                } else {
                    "hello".into()
                };
                let scenario = if large { "benchmark" } else { "ordinary" };
                let body = if endpoint == "/v1/chat/completions" {
                    json!({"model":"test","messages":[{"role":"user","content":input},{"role":"user","content":scenario}],"stream":streaming})
                } else {
                    json!({"model":"test","input":[{"role":"user","content":input},{"role":"user","content":scenario}],"stream":streaming})
                }.to_string();
                let mut first = Vec::new();
                let mut text = Vec::new();
                let mut total = Vec::new();
                let mut measured_elapsed = Duration::ZERO;
                for iteration in 0..55 {
                    let batch_started = std::time::Instant::now();
                    let samples = futures_util::future::join_all((0..concurrency).map(|_| async {
                        let request = Request::builder()
                            .method("POST")
                            .uri(endpoint)
                            .header("authorization", format!("Bearer {}", fixture.token))
                            .header("content-type", "application/json")
                            .body(Body::from(body.clone()))
                            .unwrap();
                        let started = std::time::Instant::now();
                        let response = fixture.app.clone().oneshot(request).await.unwrap();
                        assert_eq!(response.status(), StatusCode::OK);
                        let mut response_body = response.into_body();
                        let mut first_frame = None;
                        let mut first_text = None;
                        let mut completed = !streaming;
                        while let Some(frame) = response_body.frame().await {
                            let bytes = frame.unwrap().into_data().unwrap();
                            if bytes.is_empty() {
                                continue;
                            }
                            let elapsed = started.elapsed();
                            first_frame.get_or_insert(elapsed);
                            if !streaming {
                                first_text.get_or_insert(elapsed);
                                continue;
                            }
                            for line in std::str::from_utf8(&bytes).unwrap().lines() {
                                let Some(data) = line.strip_prefix("data: ") else {
                                    continue;
                                };
                                if data == "[DONE]" {
                                    completed = true;
                                    continue;
                                }
                                let value: Value = serde_json::from_str(data).unwrap();
                                completed |= value["type"] == "response.completed";
                                if value["choices"][0]["delta"]["content"]
                                    .as_str()
                                    .is_some_and(|s| !s.is_empty())
                                    || (value["type"] == "response.output_text.delta"
                                        && value["delta"].as_str().is_some_and(|s| !s.is_empty()))
                                {
                                    first_text.get_or_insert(elapsed);
                                }
                            }
                        }
                        assert!(completed);
                        (first_frame.unwrap(), first_text.unwrap(), started.elapsed())
                    }))
                    .await;
                    if iteration >= 5 {
                        measured_elapsed += batch_started.elapsed();
                        for (frame_elapsed, text_elapsed, total_elapsed) in samples {
                            first.push(frame_elapsed.as_secs_f64() * 1000.0);
                            text.push(text_elapsed.as_secs_f64() * 1000.0);
                            total.push(total_elapsed.as_secs_f64() * 1000.0);
                        }
                    }
                    fixture.observed.lock().unwrap().clear();
                }
                first.sort_by(f64::total_cmp);
                text.sort_by(f64::total_cmp);
                total.sort_by(f64::total_cmp);
                println!(
                    "history={history} large={large} {endpoint} stream={streaming} concurrency={concurrency} n={} first_frame_ms p50={:.3} first_text_ms p50={:.3} p95={:.3} total_ms p50={:.3} p95={:.3} requests_per_second={:.1}",
                    first.len(),
                    first[first.len() / 2],
                    text[text.len() / 2],
                    text[text.len() * 95 / 100],
                    total[total.len() / 2],
                    total[total.len() * 95 / 100],
                    total.len() as f64 / measured_elapsed.as_secs_f64()
                );
            }
        }
        fixture.cleanup().await;
    }
    drain.finish().unwrap();
    assert!(log.as_file().metadata().unwrap().len() > 0);
}

struct Fixture {
    app: Router,
    pool: PgPool,
    admin_pool: PgPool,
    schema: String,
    token: String,
    token_id: Uuid,
    account_id: Uuid,
    metrics: Arc<Metrics>,
    observed: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("Set TEST_DATABASE_URL to run PostgreSQL API integration tests");
        let admin_pool = PgPool::connect(&url).await.unwrap();
        let schema = format!("api_test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin_pool)
            .await
            .unwrap();
        let search_path = format!("SET search_path TO {schema}");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let query = search_path.clone();
                Box::pin(async move {
                    sqlx::query(&query).execute(connection).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        let store = PgStore::new(pool.clone());
        store.migrate().await.unwrap();
        let token = Uuid::new_v4().to_string();
        let token_id = Uuid::new_v4();
        let account_id = Uuid::new_v4();
        sqlx::query("INSERT INTO accounts(id,label) VALUES($1,'api-test')")
            .bind(account_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO api_tokens (id,label,token_hash,account_id) VALUES ($1,'api-test',$2,$3)",
        )
        .bind(token_id)
        .bind(Sha256::digest(token.as_bytes()).as_slice())
        .bind(account_id)
        .execute(&pool)
        .await
        .unwrap();
        let provider_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO provider_instances(id,account_id,kind,label) VALUES($1,$2,'codex','Fixture')")
            .bind(&provider_id)
            .bind(account_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO provider_models(provider_id,model,upstream_model) VALUES($1,'test','upstream-test')")
            .bind(&provider_id).execute(&pool).await.unwrap();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            observed: observed.clone(),
        });
        let metrics = Arc::new(Metrics::default());
        let gateway = Arc::new(Gateway::new(
            store.clone(),
            HashMap::from([
                (llmproxy::core::ProviderKind::Codex, provider),
                (
                    llmproxy::core::ProviderKind::Anthropic,
                    Arc::new(TextOnlyProvider),
                ),
            ]),
            Arc::new(ConfiguredPolicy),
            metrics.clone(),
            4,
            Duration::from_secs(10),
        ));
        let app = router(ApiState {
            gateway,
            store,
            metrics: metrics.clone(),
        });
        Self {
            app,
            pool,
            admin_pool,
            schema,
            token,
            token_id,
            account_id,
            metrics,
            observed,
        }
    }

    async fn post_response(
        &self,
        endpoint: &str,
        body: Value,
        authorization: Option<&str>,
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method("POST")
            .uri(endpoint)
            .header("content-type", "application/json");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        self.app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    async fn post(&self, endpoint: &str, body: Value) -> (StatusCode, String) {
        let response = self
            .post_response(endpoint, body, Some(&format!("Bearer {}", self.token)))
            .await;
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn cleanup(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(&self.admin_pool)
            .await
            .unwrap();
        self.admin_pool.close().await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn authenticated_protocols_preserve_roles_and_account_usage() {
    let fixture = Fixture::new().await;
    let (status, body) = fixture.post("/v1/chat/completions", json!({"model":"test","messages":[
        {"role":"system","content":"rules"}, {"role":"developer","content":"more rules"},
        {"role":"user","content":[{"type":"text","text":"hi"}]}, {"role":"assistant","content":"hello"},
        {"role":"user","content":"continue"}
    ]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hello world");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["total_tokens"], 7);
    assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 3);
    assert_eq!(
        fixture.observed.lock().unwrap()[0],
        [
            "system:rules",
            "developer:more rules",
            "user:hi",
            "assistant:hello",
            "user:continue"
        ]
    );

    let (status, body) = fixture.post("/v1/responses", json!({"model":"test", "instructions":"rules", "input":[
        {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
        {"id":"msg_previous","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"prior","annotations":[]}]},
        {"role":"assistant","content":[{"type":"input_text","text":"more"}]}
    ], "max_output_tokens":1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["status"], "incomplete");
    assert_eq!(body["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(body["output"][0]["status"], "incomplete");
    assert_eq!(body["output"][0]["content"][0]["text"], "hello world");
    assert_eq!(body["usage"]["input_tokens"], 5);
    assert_eq!(body["usage"]["input_tokens_details"]["cached_tokens"], 3);
    assert_eq!(
        fixture.observed.lock().unwrap()[1],
        [
            "system:rules",
            "user:hi",
            "assistant:prior",
            "assistant:more"
        ]
    );
    let totals: (i64, i64, i64) = sqlx::query_as("SELECT count(*),sum(input_tokens)::bigint,sum(output_tokens)::bigint FROM requests WHERE api_token_id=$1 AND outcome='succeeded'")
        .bind(fixture.token_id).fetch_one(&fixture.pool).await.unwrap();
    assert_eq!(totals, (2, 10, 4));
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let metrics = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(metrics.contains("llmproxy_requests_total"));
    assert!(metrics.contains("outcome=\"succeeded\"} 2"), "{metrics}");
    assert!(!metrics.contains(&fixture.token));
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn image_parts_keep_their_position_in_messages_and_function_results() {
    let fixture = Fixture::new().await;
    let image = format!("data:image/png;base64,{}", "A".repeat(1024 * 1024));
    let (status, body) = fixture.post("/v1/chat/completions",json!({"model":"test","messages":[
        {"role":"user","content":[{"type":"text","text":"before"},{"type":"image_url","image_url":{"url":image,"detail":"high"}},{"type":"text","text":"after"}]}
    ]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        fixture.observed.lock().unwrap()[0],
        [format!("user:before[image:{}]after", image.len())]
    );

    let url = "https://example.com/map.png";
    let result = "data:image/png;base64,AA==";
    let (status, body) = fixture.post("/v1/responses",json!({"model":"test","input":[
        {"role":"user","content":[{"type":"input_image","image_url":url},{"type":"input_text","text":"forecast"}]},
        {"type":"function_call","call_id":"call_weather","name":"weather","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_weather","output":[{"type":"input_text","text":"sunny"},{"type":"input_image","image_url":result}]}
    ]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        fixture.observed.lock().unwrap()[1],
        [
            format!("user:[image:{}]forecast", url.len()),
            "assistant:".into(),
            format!("tool:sunny[image:{}]", result.len())
        ]
    );
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn prompt_cache_fields_reach_providers_from_both_protocols() {
    let fixture = Fixture::new().await;
    let (status, body) = fixture.post("/v1/chat/completions",json!({"model":"test",
        "cache_control":{"type":"ephemeral"},"prompt_cache_key":"chat-key","messages":[
        {"role":"system","content":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral","ttl":"1h"}}]},
        {"role":"user","content":[{"type":"text","text":"hi"}]}
    ]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        fixture.observed.lock().unwrap()[0],
        [
            r#"system:rules[cache:{"ttl":"1h","type":"ephemeral"}]"#,
            "user:hi",
            r#"cache_control:{"type":"ephemeral"}"#,
            "prompt_cache_key:chat-key"
        ]
    );

    let url = "https://example.com/map.png";
    let (status, body) = fixture.post("/v1/responses",json!({"model":"test","prompt_cache_key":"responses-key","input":[
        {"role":"user","content":[{"type":"input_image","image_url":url,"cache_control":{"type":"ephemeral"}},{"type":"input_text","text":"forecast"}]}
    ]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        fixture.observed.lock().unwrap()[1],
        [
            format!(
                r#"user:[image:{}][cache:{{"type":"ephemeral"}}]forecast"#,
                url.len()
            ),
            "prompt_cache_key:responses-key".into()
        ]
    );
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn image_generation_and_edits_return_routed_image_data_and_record_usage() {
    let fixture = Fixture::new().await;
    let (status, body) = fixture
        .post(
            "/v1/images/generations",
            json!({"model":"test","prompt":"a cat","n":2,"response_format":"url","size":"1024x1024","images":[{"image_url":"data:image/png;base64,AA=="}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"],
        json!([{"b64_json":"upstream-test:a cat:1024x1024:0"}])
    );
    assert!(body["created"].is_i64());
    assert_eq!(body["usage"]["total_tokens"], 7);
    let reference = format!("data:image/png;base64,{}", "A".repeat(2 * 1024 * 1024));
    let (status, body) = fixture
        .post(
            "/v1/images/edits",
            json!({"model":"test","prompt":"a dog","size":"auto","images":[{"image_url":reference}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["data"][0]["b64_json"],
        format!("upstream-test:a dog:auto:{}", reference.len())
    );
    for (endpoint, invalid) in [
        (
            "/v1/images/generations",
            json!({"model":"test","prompt":" "}),
        ),
        ("/v1/images/edits", json!({"model":"test","prompt":"a cat"})),
        (
            "/v1/images/edits",
            json!({"model":"test","prompt":"a cat","images":[]}),
        ),
        (
            "/v1/images/edits",
            json!({"model":"test","prompt":"a cat","images":[{"file_id":"file-1"}]}),
        ),
    ] {
        let (status, body) = fixture.post(endpoint, invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint} {body}");
    }
    sqlx::query("INSERT INTO provider_instances(id,account_id,kind,label) VALUES('text-only',$1,'anthropic','Text only')")
        .bind(fixture.account_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO provider_models(provider_id,model,upstream_model) VALUES('text-only','text-only','upstream-text')")
        .execute(&fixture.pool)
        .await
        .unwrap();
    let (status, body) = fixture
        .post(
            "/v1/images/generations",
            json!({"model":"text-only","prompt":"a cat"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["error"]["message"],
        "Provider does not support image generation"
    );
    let requests: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT outcome,upstream_model,output_tokens FROM requests WHERE api_token_id=$1 ORDER BY started_at",
    )
    .bind(fixture.token_id)
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        requests,
        [
            ("succeeded".to_owned(), "upstream-test".to_owned(), Some(2)),
            ("succeeded".to_owned(), "upstream-test".to_owned(), Some(2)),
            ("failed".to_owned(), "upstream-text".to_owned(), None)
        ]
    );
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn streams_have_stable_ids_ordered_events_and_correct_terminals() {
    let fixture = Fixture::new().await;
    let (status, body) = fixture.post("/v1/chat/completions", json!({"model":"test","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data: Vec<_> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(data.last(), Some(&"[DONE]"));
    let chunks: Vec<Value> = data[..data.len() - 1]
        .iter()
        .map(|value| serde_json::from_str(value).unwrap())
        .collect();
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(chunks[1]["choices"][0]["delta"]["content"], "hello ");
    assert_eq!(chunks[3]["choices"][0]["finish_reason"], "stop");
    assert_eq!(chunks[4]["usage"]["total_tokens"], 7);
    assert!(chunks.iter().all(|chunk| chunk["id"] == chunks[0]["id"]));

    for length in [false, true] {
        let mut request = json!({"model":"test","input":"hi","stream":true});
        if length {
            request["max_output_tokens"] = json!(1);
        }
        let (status, body) = fixture.post("/v1/responses", request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let events: Vec<Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|value| serde_json::from_str(value).unwrap())
            .collect();
        assert_eq!(events[0]["type"], "response.created");
        assert_eq!(events[1]["type"], "response.in_progress");
        assert_eq!(events[2]["type"], "response.output_item.added");
        let last = events.last().unwrap();
        assert_eq!(
            last["type"],
            if length {
                "response.incomplete"
            } else {
                "response.completed"
            }
        );
        assert_eq!(last["response"]["id"], events[0]["response"]["id"]);
        assert_eq!(last["response"]["output"][0]["id"], events[2]["item"]["id"]);
        assert_eq!(
            last["response"]["output"][0]["content"][0]["text"],
            "hello world"
        );
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event["sequence_number"], index);
        }
    }
    for (endpoint, mut request) in [
        (
            "/v1/chat/completions",
            json!({"model":"test","messages":[{"role":"user","content":"fail"}]}),
        ),
        ("/v1/responses", json!({"model":"test","input":"fail"})),
    ] {
        let (status, body) = fixture.post(endpoint, request.clone()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        request["stream"] = json!(true);
        let (status, body) = fixture.post(endpoint, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Controlled provider failure"));
        assert!(!body.contains("[DONE]"));
        assert!(!body.contains("response.completed"));
        if endpoint == "/v1/responses" {
            assert!(body.contains("response.failed"));
        }
    }
    for (endpoint, request) in [
        (
            "/v1/chat/completions",
            json!({"model":"test","messages":[{"role":"user","content":"setup error"}],"stream":true}),
        ),
        (
            "/v1/responses",
            json!({"model":"test","input":"setup error","stream":true}),
        ),
    ] {
        let (status, body) = fixture.post(endpoint, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!body.contains("response.created"));
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn streams_start_before_the_provider_produces_output() {
    let fixture = Fixture::new().await;
    for (endpoint, request, opening) in [
        (
            "/v1/chat/completions",
            json!({"model":"test","messages":[{"role":"user","content":"silent"}],"stream":true}),
            "\"role\":\"assistant\"",
        ),
        (
            "/v1/responses",
            json!({"model":"test","input":"silent","stream":true}),
            "event: response.created",
        ),
    ] {
        let authorization = format!("Bearer {}", fixture.token);
        let mut response = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.post_response(endpoint, request, Some(&authorization)),
        )
        .await
        .expect("response headers waited for provider output");
        assert_eq!(response.status(), StatusCode::OK);
        let frame = tokio::time::timeout(Duration::from_secs(5), response.body_mut().frame())
            .await
            .expect("opening event waited for provider output")
            .unwrap()
            .unwrap();
        let data = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
        assert!(data.contains(opening), "{data}");
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unsupported_options_are_ignored_and_supported_options_still_apply() {
    let fixture = Fixture::new().await;
    let (status, body) = fixture
        .post(
            "/v1/chat/completions",
            json!({"model":"test","messages":[
                {"role":"assistant","content":"hello","annotations":[{}],"status":"other"},
                {"role":"user","content":[{"type":"text","text":"hi","extra":true}]}
            ],"n":2,"stream_options":{"include_usage":true},"max_tokens":2,"max_completion_tokens":1,
            "tools":[{"type":"unknown"}],"tool_choice":"required"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["choices"][0]["finish_reason"], "length");
    assert_eq!(body["choices"].as_array().unwrap().len(), 1);

    let (status, body) = fixture.post("/v1/responses",json!({"model":"test","input":"search","store":true,
        "previous_response_id":"x","tools":[{"type":"web_search","filters":{}},{"type":"web_search_preview"}],
        "tool_choice":{"type":"web_search"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["store"],
        false
    );
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn invalid_requests_and_revoked_tokens_do_not_reach_providers() {
    let mut fixture = Fixture::new().await;
    for endpoint in [
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/images/generations",
        "/v1/images/edits",
    ] {
        assert_eq!(
            fixture
                .post_response(endpoint, json!({}), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        fixture
            .post_response("/v1/responses", json!({}), Some("Basic ignored"))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for request in [
        json!({"model":"test","messages":[{"role":"tool","content":"hi"}]}),
        json!({"model":"test","messages":[{"role":"user","content":"hi"}],"temperature":3}),
        json!({"model":"test","messages":[{"role":"user","content":"hi"}],"tool_choice":{"type":"function","function":{"name":"missing"}}}),
        json!({"model":"test","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"x"}}]}]}),
        json!({"model":"test","messages":[],"n":2}),
        json!({"model":"test","messages":[{"role":"user","content":"hi"}],"max_tokens":0}),
    ] {
        let (status, body) = fixture.post("/v1/chat/completions", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    for request in [
        json!({"model":"test","input":[{"role":"user","content":[{"type":"input_image","file_id":"file-1"}]}]}),
        json!({"model":"test","input":[{"type":"unknown","role":"user","content":"hi"}]}),
    ] {
        assert_eq!(
            fixture.post("/v1/responses", request).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    sqlx::query("UPDATE api_tokens SET revoked_at=now() WHERE id=$1")
        .bind(fixture.token_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let request = json!({"model":"test","input":"hi"});
    assert_eq!(
        fixture.post("/v1/responses", request.clone()).await.0,
        StatusCode::UNAUTHORIZED
    );
    fixture.token = "invalid".into();
    assert_eq!(
        fixture.post("/v1/responses", request).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(fixture.observed.lock().unwrap().is_empty());
    let count: (i64,) = sqlx::query_as("SELECT count(*) FROM requests WHERE api_token_id=$1")
        .bind(fixture.token_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(count.0, 0);
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn client_function_calls_round_trip_through_both_protocols() {
    let fixture = Fixture::new().await;
    let function = json!({"name":"weather","description":"Get weather","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}});
    let tools = json!([{"type":"function","function":function}]);
    let request = json!({"model":"test","messages":[{"role":"user","content":"call tool"}],"tools":tools,"tool_choice":"required"});
    let (status, body) = fixture.post("/v1/chat/completions", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    let message = &body["choices"][0]["message"];
    assert!(message["content"].is_null());
    assert_eq!(message["tool_calls"][0]["id"], "call_weather");
    assert_eq!(
        message["tool_calls"][0]["function"]["arguments"],
        "{\"city\":\"Seoul\"}"
    );
    let (status, body) = fixture.post("/v1/chat/completions",json!({"model":"test","messages":[
        {"role":"user","content":"call tool"}, message, {"role":"tool","tool_call_id":"call_weather","content":"Sunny"}
    ],"tools":tools})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["choices"][0]["message"]["content"],
        "hello world"
    );
    let mut stream_request = request;
    stream_request["stream"] = json!(true);
    let (status, body) = fixture.post("/v1/chat/completions", stream_request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chunks: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        chunks[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
        "weather"
    );
    assert_eq!(
        chunks[2]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
        "\"Seoul\"}"
    );
    assert_eq!(chunks[3]["choices"][0]["finish_reason"], "tool_calls");

    let mut function = function;
    function["type"] = json!("function");
    let request = json!({"model":"test","input":"call tool","tools":[function],"tool_choice":{"type":"function","name":"weather"}});
    let (status, body) = fixture.post("/v1/responses", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"].as_array().unwrap().len(), 1);
    assert_eq!(body["output"][0]["type"], "function_call");
    assert_eq!(body["output"][0]["call_id"], "call_weather");
    let (status,body) = fixture.post("/v1/responses",json!({"model":"test","tools":[function],"input":[
        {"role":"user","content":"call tool"},body["output"][0],{"type":"function_call_output","call_id":"call_weather","output":"Sunny"}
    ]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["output"][0]["content"][0]["text"],
        "hello world"
    );
    let mut request = request;
    request["stream"] = json!(true);
    let (status, body) = fixture.post("/v1/responses", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[2]["item"]["type"], "function_call");
    assert_eq!(events[3]["type"], "response.function_call_arguments.delta");
    assert_eq!(events[5]["type"], "response.function_call_arguments.done");
    assert_eq!(events[5]["arguments"], "{\"city\":\"Seoul\"}");
    assert!(!body.contains("response.content_part"));
    for endpoint in ["/v1/chat/completions", "/v1/responses"] {
        for stream in [false, true] {
            let request = if endpoint == "/v1/chat/completions" {
                json!({"model":"test","messages":[{"role":"user","content":"changed call"}],"stream":stream})
            } else {
                json!({"model":"test","input":"changed call","stream":stream})
            };
            let (status, body) = fixture.post(endpoint, request).await;
            assert_eq!(
                status,
                if stream {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_GATEWAY
                }
            );
            assert!(body.contains("Function call identity changed during streaming"));
            assert!(!body.contains("[DONE]") && !body.contains("response.completed"));
        }
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn native_web_search_returns_citations_and_responses_search_events() {
    let fixture = Fixture::new().await;
    let (status,body) = fixture.post("/v1/chat/completions",json!({"model":"test","messages":[{"role":"user","content":"search"}],"web_search_options":{}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "Sunny");
    assert_eq!(
        body["choices"][0]["message"]["annotations"][0]["url_citation"]["url"],
        "https://example.com/weather"
    );
    let (status, followup) = fixture.post("/v1/chat/completions",json!({"model":"test","messages":[
        {"role":"user","content":"search"},body["choices"][0]["message"],{"role":"user","content":"continue"}
    ],"web_search_options":{}})).await;
    assert_eq!(status, StatusCode::OK, "{followup}");
    assert_eq!(
        fixture.observed.lock().unwrap().last().unwrap(),
        &["user:search", "assistant:Sunny", "user:continue"]
    );
    let request = json!({"model":"test","input":"search","tools":[{"type":"web_search"}]});
    let (status, body) = fixture.post("/v1/responses", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["output"][0]["type"], "web_search_call");
    assert_eq!(body["output"][0]["action"]["query"], "weather");
    assert_eq!(
        body["output"][1]["content"][0]["annotations"][0]["url"],
        "https://example.com/weather"
    );
    let mut history = vec![json!({"role":"user","content":"search"})];
    history.extend(body["output"].as_array().unwrap().iter().cloned());
    history.push(json!({"role":"user","content":"continue"}));
    let (status, followup) = fixture
        .post(
            "/v1/responses",
            json!({"model":"test","input":history,"tools":[{"type":"web_search"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{followup}");
    assert_eq!(
        fixture.observed.lock().unwrap().last().unwrap(),
        &["user:search", "assistant:Sunny", "user:continue"]
    );
    let mut request = request;
    request["stream"] = json!(true);
    let (status, body) = fixture.post("/v1/responses", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("response.web_search_call.searching"));
    assert!(body.contains("response.web_search_call.completed"));
    assert!(body.contains("response.output_text.annotation.added"));
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], index);
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn api_tokens_share_account_usage() {
    let fixture = Fixture::new().await;
    let second_token = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO api_tokens(id,account_id,label,token_hash) VALUES($1,$2,'second',$3)")
        .bind(Uuid::new_v4())
        .bind(fixture.account_id)
        .bind(Sha256::digest(second_token.as_bytes()).as_slice())
        .execute(&fixture.pool)
        .await
        .unwrap();
    for token in [&fixture.token, &second_token] {
        let response = fixture
            .post_response(
                "/v1/responses",
                json!({"model":"test","input":"hi"}),
                Some(&format!("Bearer {token}")),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let totals: (i64,i64,i64) = sqlx::query_as("SELECT count(*),sum(input_tokens)::bigint,sum(output_tokens)::bigint FROM requests WHERE account_id=$1")
        .bind(fixture.account_id).fetch_one(&fixture.pool).await.unwrap();
    assert_eq!(totals, (2, 10, 4));
    sqlx::query("UPDATE accounts SET enabled=false WHERE id=$1")
        .bind(fixture.account_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .post("/v1/responses", json!({"model":"test","input":"hi"}))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(fixture.observed.lock().unwrap().len(), 2);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn models_lists_each_alias_routed_to_an_enabled_provider_once() {
    let fixture = Fixture::new().await;
    for (enabled, model) in [(true, "test"), (true, "extra"), (false, "disabled")] {
        let provider_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO provider_instances(id,account_id,kind,label,enabled) VALUES($1,$2,'codex','Other',$3)")
            .bind(&provider_id).bind(fixture.account_id).bind(enabled)
            .execute(&fixture.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO provider_models(provider_id,model,upstream_model) VALUES($1,$2,'upstream')",
        )
        .bind(&provider_id)
        .bind(model)
        .execute(&fixture.pool)
        .await
        .unwrap();
    }
    let list = |authorization: Option<String>| {
        let mut request = Request::builder().uri("/v1/models");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        fixture
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
    };
    assert_eq!(list(None).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let response = list(Some(format!("Bearer {}", fixture.token)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"object":"list","data":[
            {"id":"extra","object":"model","created":0,"owned_by":"llmproxy"},
            {"id":"test","object":"model","created":0,"owned_by":"llmproxy"},
        ]})
    );
    fixture.cleanup().await;
}

#[derive(Clone)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn json_logs_include_correlated_bodies_and_never_authentication_headers() {
    // Isolate global tracing callsite interest from concurrently running API tests.
    if std::env::var_os("LLMPROXY_LOG_TEST_CHILD").is_none() {
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "json_logs_include_correlated_bodies_and_never_authentication_headers",
                "--ignored",
            ])
            .env("LLMPROXY_LOG_TEST_CHILD", "1")
            .status()
            .await
            .unwrap();
        assert!(status.success());
        return;
    }
    let fixture = Fixture::new().await;
    let logs = Arc::new(Mutex::new(Vec::new()));
    let (writer, drain) = llmproxy::logging::writer(LogBuffer(logs.clone()));
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_ansi(false)
        .with_writer(writer)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let (collected,chat_sse,response_sse) = async {
        let (status,collected) = fixture.post("/v1/chat/completions",json!({"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"log input"},{"type":"image_url","image_url":{"url":"data:image/png;base64,c2VjcmV0"}}]}]})).await;
        assert_eq!(status,StatusCode::OK,"{collected}");
        let (status,chat_sse) = fixture.post("/v1/chat/completions",json!({"model":"test","messages":[{"role":"user","content":"log stream"}],"stream":true})).await;
        assert_eq!(status,StatusCode::OK,"{chat_sse}");
        let (status,response_sse) = fixture.post("/v1/responses",json!({"model":"test","input":"log stream","stream":true,"extra":{"image_url":"https://example.com/private.png"}})).await;
        assert_eq!(status,StatusCode::OK,"{response_sse}");
        assert_eq!(fixture.post("/v1/responses",json!({"model":"test","input":"setup error","stream":true})).await.0,StatusCode::BAD_REQUEST);
        assert_eq!(fixture.post("/v1/chat/completions",json!({"model":"test","messages":[{"role":"user","content":"fail"}]})).await.0,StatusCode::BAD_GATEWAY);
        assert_eq!(fixture.post_response("/v1/responses",json!({"model":"test","input":"hi"}),Some("Bearer secret-invalid-token")).await.status(),StatusCode::UNAUTHORIZED);
        (collected,chat_sse,response_sse)
    }.await;
    for (endpoint, request) in [
        (
            "/v1/chat/completions",
            json!({"model":"test","messages":[{"role":"user","content":"fail"}],"stream":true}),
        ),
        (
            "/v1/responses",
            json!({"model":"test","input":"fail","stream":true}),
        ),
    ] {
        let (status, body) = fixture.post(endpoint, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut partial = fixture
            .post_response(
                endpoint,
                request,
                Some(&format!("Bearer {}", fixture.token)),
            )
            .await
            .into_body();
        while let Some(frame) = partial.frame().await {
            let data = frame.unwrap().into_data().unwrap();
            if std::str::from_utf8(&data).unwrap().contains("hello ") {
                break;
            }
        }
        drop(partial);
    }
    drain.finish().unwrap();
    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(!logs.contains("c2VjcmV0"));
    assert!(!logs.contains("private.png"));
    assert!(!logs.contains(&fixture.token));
    assert!(!logs.contains("secret-invalid-token"));
    assert!(!logs.to_lowercase().contains("authorization"));
    let events: Vec<Value> = logs
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let requests: Vec<_> = events
        .iter()
        .filter(|event| {
            event["fields"]["event"] == "api_request"
                && event["fields"]["account_id"] == fixture.account_id.to_string()
        })
        .collect();
    assert_eq!(requests.len(), 9, "{logs}");
    for request in &requests {
        assert_eq!(
            request["fields"]["account_id"],
            fixture.account_id.to_string()
        );
        Uuid::parse_str(request["fields"]["request_id"].as_str().unwrap()).unwrap();
    }
    let request: Value =
        serde_json::from_str(requests[0]["fields"]["body_json"].as_str().unwrap()).unwrap();
    assert_eq!(request["messages"][0]["content"][0]["text"], "log input");
    assert_eq!(request["messages"][0]["content"][1]["image_url"], "[image]");
    assert!(!logs.contains("api_response_chunk"));
    let logged = |index: usize| {
        let id = &requests[index]["fields"]["request_id"];
        let mut responses = events.iter().filter(|event| {
            event["fields"]["event"] == "api_response" && event["fields"]["request_id"] == *id
        });
        let fields = &responses.next().expect("missing response log")["fields"];
        assert!(
            responses.next().is_none(),
            "duplicate response log for {id}"
        );
        assert_eq!(fields["account_id"], fixture.account_id.to_string());
        serde_json::from_str::<Value>(fields["body_json"].as_str().unwrap()).unwrap()
    };
    let mut chat: Value = serde_json::from_str(&collected).unwrap();
    assert_eq!(logged(0), chat);
    let first: Value = serde_json::from_str(
        chat_sse
            .lines()
            .next()
            .unwrap()
            .strip_prefix("data: ")
            .unwrap(),
    )
    .unwrap();
    chat["id"] = first["id"].clone();
    chat["created"] = first["created"].clone();
    assert_eq!(logged(1), chat);
    let last: Value = serde_json::from_str(
        response_sse
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(logged(2), last["response"]);

    for (index, path) in [
        (5, "/choices/0/message/content"),
        (7, "/output/0/content/0/text"),
    ] {
        let failed = logged(index);
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"]["message"], "Controlled provider failure");
        assert_eq!(failed.pointer(path).unwrap(), "hello world");
        assert_eq!(failed["usage"]["total_tokens"], 7);
        let cancelled = logged(index + 1);
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled.pointer(path).unwrap(), "hello ");
    }
    let error = events
        .iter()
        .find(|event| {
            event["fields"]["event"] == "api_error"
                && event["fields"]["error_kind"] == "unauthorized"
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(error["fields"]["body_json"].as_str().unwrap()).unwrap()["error"]
            ["code"],
        "unauthorized"
    );
    for (index, kind) in [(3, "invalid_request"), (4, "upstream")] {
        let error = events
            .iter()
            .find(|event| {
                event["fields"]["event"] == "api_error"
                    && event["fields"]["error_kind"] == kind
                    && event["fields"]["account_id"] == fixture.account_id.to_string()
            })
            .unwrap();
        assert_eq!(
            error["fields"]["request_id"],
            requests[index]["fields"]["request_id"]
        );
        assert_eq!(
            error["fields"]["account_id"],
            fixture.account_id.to_string()
        );
        serde_json::from_str::<Value>(error["fields"]["body_json"].as_str().unwrap()).unwrap();
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn hosted_code_interpreter_returns_responses_items_and_accepts_them_as_history() {
    let fixture = Fixture::new().await;
    let request = json!({"model":"test","input":"interpret","tools":[
        {"type":"code_interpreter","container":{"type":"auto"}},{"type":"code_interpreter"},{"type":"image_generation"}]});
    let (status, body) = fixture.post("/v1/responses", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["output"][0],
        json!({"id":"ci_1","type":"code_interpreter_call","status":"completed","code":"print(1)","outputs":null})
    );
    let mut history = vec![
        json!({"role":"user","content":"interpret"}),
        json!({"id":"ws_1","type":"web_search_call","status":"failed"}),
    ];
    history.extend(body["output"].as_array().unwrap().iter().cloned());
    history.push(json!({"role":"user","content":"continue"}));
    let (status, followup) = fixture
        .post("/v1/responses", json!({"model":"test","input":history}))
        .await;
    assert_eq!(status, StatusCode::OK, "{followup}");
    assert_eq!(
        fixture.observed.lock().unwrap().last().unwrap(),
        &["user:interpret", "assistant:1", "user:continue"]
    );
    let mut request = request;
    request["stream"] = json!(true);
    let (status, body) = fixture.post("/v1/responses", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("response.code_interpreter_call.interpreting"));
    assert!(body.contains("response.code_interpreter_call.completed"));
    fixture.cleanup().await;
}
