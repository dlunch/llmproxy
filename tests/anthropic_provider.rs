use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt;
use llmproxy::{
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, FunctionDefinition,
        InferenceRequest, Message, Provider, ProviderEvent, ProxyError, Role, ServerToolCall,
        ServerToolStatus, Tool, ToolCall, ToolChoice, WebAction,
    },
    providers::anthropic::AnthropicProvider,
    store::PgStore,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

type Captured = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

fn sse(events: &[Value]) -> Response {
    let text = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
    // Small chunks split lines and UTF-8 sequences across reads.
    let chunks = text
        .into_bytes()
        .chunks(7)
        .map(|chunk| Ok::<_, std::convert::Infallible>(chunk.to_vec()))
        .collect::<Vec<_>>();
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(futures_util::stream::iter(
            chunks,
        )))
        .unwrap()
}

fn start(usage: Value) -> Value {
    json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":usage}})
}

fn text_block(index: usize, text: &str) -> [Value; 3] {
    [
        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

fn stop(reason: &str, usage: Value) -> [Value; 2] {
    [
        json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":usage}),
        json!({"type":"message_stop"}),
    ]
}

async fn respond(captured: Captured, headers: HeaderMap, body: Value) -> Response {
    let model = body["model"].as_str().unwrap().to_owned();
    let resumed = body["messages"].as_array().unwrap().last().unwrap()["role"] == "assistant";
    captured.lock().unwrap().push((headers, body));
    let mut events = vec![start(
        json!({"input_tokens":10,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":1}),
    )];
    match model.as_str() {
        "text" => {
            events.push(json!({"type":"ping"}));
            events.extend(text_block(0, "안녕🙂"));
            events.extend(stop("end_turn", json!({"output_tokens":7})));
        }
        "tools" => {
            events.push(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}));
            events.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}));
            events.push(json!({"type":"content_block_stop","index":0}));
            events.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"weather","input":{}}}));
            for fragment in ["{\"city\":", "\"Seoul\"}"] {
                events.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":fragment}}));
            }
            events.push(json!({"type":"content_block_stop","index":1}));
            events.push(json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_2","name":"weather","input":{}}}));
            events.push(json!({"type":"content_block_stop","index":2}));
            // A search called in the same parallel group as a function is not run by the API.
            events.push(json!({"type":"content_block_start","index":3,"content_block":{"type":"server_tool_use","id":"srvtoolu_2","name":"web_search","input":{}}}));
            events.push(json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"seoul\"}"}}));
            events.push(json!({"type":"content_block_stop","index":3}));
            events.extend(stop("tool_use", json!({"output_tokens":9})));
        }
        "search" if !resumed => {
            events.extend(text_block(0, "앞🙂"));
            events.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{}}}));
            events.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"rust\"}"}}));
            events.push(json!({"type":"content_block_stop","index":1}));
            events.push(json!({"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://rust-lang.org","title":"Rust","encrypted_content":"opaque"}]}}));
            events.push(json!({"type":"content_block_stop","index":2}));
            events.push(json!({"type":"content_block_start","index":3,"content_block":{"type":"text","text":"","citations":[]}}));
            events.push(json!({"type":"content_block_delta","index":3,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://rust-lang.org","title":"Rust","encrypted_index":"idx","cited_text":"Rust"}}}));
            events.push(json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"Rust 1"}}));
            events.push(json!({"type":"content_block_stop","index":3}));
            events.push(json!({"type":"content_block_start","index":4,"content_block":{"type":"server_tool_use","id":"srvtoolu_2","name":"web_fetch","input":{}}}));
            events.push(json!({"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":"{\"url\":\"https://rust-lang.org/learn\"}"}}));
            events.push(json!({"type":"content_block_stop","index":4}));
            events.push(json!({"type":"content_block_start","index":5,"content_block":{"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_2","content":{"type":"web_fetch_tool_result_error","error_code":"too_many_requests"}}}));
            events.push(json!({"type":"content_block_stop","index":5}));
            events.push(json!({"type":"content_block_start","index":6,"content_block":{"type":"server_tool_use","id":"srvtoolu_3","name":"bash_code_execution","input":{}}}));
            events.push(json!({"type":"content_block_delta","index":6,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"echo 1\"}"}}));
            events.push(json!({"type":"content_block_stop","index":6}));
            events.push(json!({"type":"content_block_start","index":7,"content_block":{"type":"bash_code_execution_tool_result","tool_use_id":"srvtoolu_3","content":{"type":"bash_code_execution_result","stdout":"1\n","stderr":"","return_code":0,"content":[]}}}));
            events.push(json!({"type":"content_block_stop","index":7}));
            events.push(json!({"type":"message_delta","delta":{"stop_reason":"pause_turn","stop_sequence":null,"container":{"id":"container_1","expires_at":"2026-12-17T00:00:00Z"}},"usage":{"input_tokens":20,"output_tokens":5}}));
            events.push(json!({"type":"message_stop"}));
        }
        "search" => {
            events.extend(text_block(0, "끝"));
            events.extend(stop("end_turn", json!({"output_tokens":4})));
        }
        "overloaded" => {
            events.extend(text_block(0, "partial"));
            events.push(
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            );
        }
        "invalid" => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}})),
            )
                .into_response();
        }
        "out-of-credits" => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}})),
            )
                .into_response();
        }
        "unauthorized" => return (StatusCode::UNAUTHORIZED, "SECRET").into_response(),
        "rate-limited" => return (StatusCode::TOO_MANY_REQUESTS, "SECRET").into_response(),
        other => panic!("unknown model {other}"),
    }
    sse(&events)
}

struct Fixture {
    provider: AnthropicProvider,
    captured: Captured,
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    schema: String,
}

impl Fixture {
    async fn cleanup(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture() -> Fixture {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let schema = format!("anthropic_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let options = url
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap()
        .options([("search_path", schema.as_str())]);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let store = PgStore::new(pool.clone());
    store.migrate().await.unwrap();
    let account = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO accounts(id,label) VALUES ($1,'Anthropic fixture')")
        .bind(account)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO provider_instances(id,account_id,kind,label) VALUES ('anthropic-main',$1,'anthropic','Anthropic')")
        .bind(account)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO provider_credentials(provider_id,access_token) VALUES ('anthropic-main','sk-fixture')")
        .execute(&pool)
        .await
        .unwrap();
    let captured = Captured::default();
    let state = captured.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            respond(state.clone(), headers, body)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = AnthropicProvider::new(
        store,
        reqwest::Client::new(),
        format!("http://{address}/v1/messages"),
        Arc::new(llmproxy::metrics::Metrics::default()),
    );
    Fixture {
        provider,
        captured,
        pool,
        admin,
        schema,
    }
}

fn message(role: Role, content: &str) -> Message {
    Message {
        role,
        content: vec![ContentPart {
            content: Content::Text(content.into()),
            cache_control: None,
        }],
        tool_calls: vec![],
        tool_call_id: None,
    }
}

fn request(model: &str) -> InferenceRequest {
    InferenceRequest {
        model: model.into(),
        messages: vec![message(Role::User, "Hello")],
        max_output_tokens: None,
        temperature: None,
        top_p: None,
        stop: vec![],
        tools: vec![],
        tool_choice: ToolChoice::Auto,
        cache_control: None,
        prompt_cache_key: None,
    }
}

async fn infer(
    provider: &AnthropicProvider,
    request: InferenceRequest,
) -> Result<EventStream, ProxyError> {
    provider
        .infer("anthropic-main", request, CancellationToken::new())
        .await
}

async fn events(
    provider: &AnthropicProvider,
    request: InferenceRequest,
) -> Vec<Result<ProviderEvent, ProxyError>> {
    infer(provider, request).await.unwrap().collect().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn maps_requests_and_streams_text_and_function_calls() {
    let fixture = fixture().await;
    let (provider, captured) = (&fixture.provider, &fixture.captured);
    let mut text = events(provider, request("text")).await.into_iter();
    assert!(matches!(text.next(), Some(Ok(ProviderEvent::TextDelta(text))) if text == "안녕🙂"));
    assert!(
        matches!(text.next(), Some(Ok(ProviderEvent::Usage(usage))) if usage.input_tokens == 15 && usage.cached_tokens == 3 && usage.output_tokens == 7)
    );
    assert!(matches!(
        text.next(),
        Some(Ok(ProviderEvent::Finished(FinishReason::Stop)))
    ));
    assert!(text.next().is_none());
    {
        let captured = captured.lock().unwrap();
        let (headers, body) = &captured[0];
        assert_eq!(headers["x-api-key"], "sk-fixture");
        assert_eq!(headers["anthropic-version"], "2026-10-21");
        assert_eq!(
            *body,
            json!({"model":"text","stream":true,"max_tokens":64000,"messages":[{"role":"user","content":[{"type":"text","text":"Hello"}]}]})
        );
    }

    let mut tools = request("tools");
    tools.messages = vec![
        message(Role::System, "Be concise"),
        message(Role::Developer, "Use metric units"),
        message(Role::User, "Weather?"),
        Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: vec![
                ToolCall {
                    id: "call-1".into(),
                    name: "weather".into(),
                    arguments: "{\"city\":\"Seoul\"}".into(),
                },
                ToolCall {
                    id: "call-2".into(),
                    name: "weather".into(),
                    arguments: "{}".into(),
                },
            ],
            tool_call_id: None,
        },
        Message {
            tool_call_id: Some("call-1".into()),
            ..message(Role::Tool, "sunny")
        },
        Message {
            tool_call_id: Some("call-2".into()),
            ..message(Role::Tool, "")
        },
    ];
    tools.messages[2].content.push(ContentPart {
        content: Content::Image("https://example.com/map.png".into()),
        cache_control: None,
    });
    tools.messages[4].content.push(ContentPart {
        content: Content::Image("data:image/png;base64,AA==".into()),
        cache_control: None,
    });
    tools.temperature = Some(0.5);
    tools.max_output_tokens = Some(512);
    tools.stop = vec!["END".into()];
    tools.tools = vec![
        Tool::Function(FunctionDefinition {
            name: "weather".into(),
            description: Some("Find weather".into()),
            parameters: json!({"type":"object","additionalProperties":false}),
            strict: Some(true),
        }),
        Tool::WebSearch,
    ];
    tools.tool_choice = ToolChoice::Function("weather".into());
    let mut arguments = [String::new(), String::new()];
    let mut ids = Vec::new();
    let mut searches = Vec::new();
    let mut finished = false;
    for event in events(provider, tools).await {
        match event.unwrap() {
            ProviderEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments: delta,
            } => {
                if let Some(id) = id {
                    assert_eq!(name.as_deref(), Some("weather"));
                    ids.push((index, id));
                }
                arguments[index].push_str(&delta);
            }
            ProviderEvent::ServerTool { id, status, .. } => {
                assert_eq!(id, "srvtoolu_2");
                searches.push(status);
            }
            ProviderEvent::Usage(usage) => assert_eq!(usage.output_tokens, 9),
            ProviderEvent::Finished(reason) => {
                assert!(matches!(reason, FinishReason::ToolCalls));
                finished = true;
            }
            _ => panic!("unexpected event"),
        }
    }
    assert!(finished);
    // The deferred search is closed before the turn finishes.
    assert!(matches!(
        searches[..],
        [
            ServerToolStatus::InProgress,
            ServerToolStatus::Running,
            ServerToolStatus::Completed
        ]
    ));
    assert_eq!(ids, [(0, "toolu_1".to_owned()), (1, "toolu_2".to_owned())]);
    assert_eq!(arguments, ["{\"city\":\"Seoul\"}", "{}"]);
    assert_eq!(
        captured.lock().unwrap()[1].1,
        json!({"model":"tools","stream":true,"max_tokens":512,
            "system":"Be concise\n\nUse metric units",
            "messages":[
                {"role":"user","content":[{"type":"text","text":"Weather?"},{"type":"image","source":{"type":"url","url":"https://example.com/map.png"}}]},
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"call-1","name":"weather","input":{"city":"Seoul"}},
                    {"type":"tool_use","id":"call-2","name":"weather","input":{}}]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call-1","content":[{"type":"text","text":"sunny"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]},
                    {"type":"tool_result","tool_use_id":"call-2","content":""}]}],
            "stop_sequences":["END"],
            "tools":[
                {"name":"weather","eager_input_streaming":true,"description":"Find weather","input_schema":{"type":"object","additionalProperties":false},"strict":true},
                {"type":"web_search_20250305","name":"web_search"},
                {"type":"web_fetch_20250910","name":"web_fetch"}],
            "tool_choice":{"type":"tool","name":"weather"}})
    );

    let mut unanswered = request("not-called");
    unanswered.messages.push(message(Role::Assistant, "Hi"));
    assert!(
        matches!(infer(provider, unanswered).await, Err(error) if matches!(error.kind, ErrorKind::InvalidRequest))
    );
    assert_eq!(captured.lock().unwrap().len(), 2);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn forwards_client_cache_markers() {
    let fixture = fixture().await;
    let mut cached = request("text");
    let marker = json!({"type":"ephemeral","ttl":"1h"});
    cached.cache_control = Some(json!({"type":"ephemeral"}));
    cached.prompt_cache_key = Some("ignored".into());
    cached.messages = vec![
        message(Role::System, "Be concise"),
        message(Role::Developer, "Use metric units"),
        message(Role::User, "Weather?"),
        Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "weather".into(),
                arguments: "{}".into(),
            }],
            tool_call_id: None,
        },
        Message {
            tool_call_id: Some("call-1".into()),
            ..message(Role::Tool, "sunny")
        },
    ];
    cached.messages[1].content[0].cache_control = Some(marker.clone());
    cached.messages[2].content[0].cache_control = Some(marker.clone());
    cached.messages[4].content[0].cache_control = Some(marker.clone());
    cached.messages[4].content.push(ContentPart {
        content: Content::Image("https://example.com/map.png".into()),
        cache_control: None,
    });
    for event in events(&fixture.provider, cached).await {
        event.unwrap();
    }
    assert_eq!(
        fixture.captured.lock().unwrap()[0].1,
        json!({"model":"text","stream":true,"max_tokens":64000,"cache_control":{"type":"ephemeral"},
            "system":[{"type":"text","text":"Be concise"},{"type":"text","text":"Use metric units","cache_control":marker}],
            "messages":[
                {"role":"user","content":[{"type":"text","text":"Weather?","cache_control":marker}]},
                {"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"weather","input":{}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","cache_control":marker,
                    "content":[{"type":"text","text":"sunny"},{"type":"image","source":{"type":"url","url":"https://example.com/map.png"}}]}]}]})
    );
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn resumes_paused_server_tools_with_citations() {
    let fixture = fixture().await;
    let (provider, captured) = (&fixture.provider, &fixture.captured);
    let mut search = request("search");
    search.tools = vec![Tool::WebSearch, Tool::CodeInterpreter];
    search.max_output_tokens = Some(100);
    let mut text = String::new();
    let mut searches = Vec::new();
    let mut citations = Vec::new();
    let mut usage = Vec::new();
    let mut finished = false;
    for event in events(provider, search).await {
        match event.unwrap() {
            ProviderEvent::TextDelta(delta) => text.push_str(&delta),
            ProviderEvent::ServerTool { id, call, status } => {
                let detail = match call {
                    ServerToolCall::WebSearch(None)
                    | ServerToolCall::CodeInterpreter { code: None } => String::new(),
                    ServerToolCall::WebSearch(Some(WebAction::Search { query })) => {
                        format!(" search {query}")
                    }
                    ServerToolCall::WebSearch(Some(WebAction::OpenPage { url })) => {
                        format!(" open {url}")
                    }
                    ServerToolCall::CodeInterpreter { code: Some(code) } => format!(" code {code}"),
                    _ => panic!("unexpected server tool call"),
                };
                let status = match status {
                    ServerToolStatus::InProgress => "in_progress",
                    ServerToolStatus::Running => "running",
                    ServerToolStatus::Completed => "completed",
                    ServerToolStatus::Failed => "failed",
                };
                searches.push(format!("{id} {status}{detail}"));
            }
            ProviderEvent::Citation {
                url,
                title,
                start_index,
                end_index,
            } => citations.push((url, title, start_index, end_index)),
            ProviderEvent::Usage(value) => {
                usage.push((value.input_tokens, value.cached_tokens, value.output_tokens))
            }
            ProviderEvent::Finished(reason) => {
                assert!(matches!(reason, FinishReason::Stop));
                finished = true;
            }
            ProviderEvent::ToolCallDelta { .. } => panic!("unexpected function call"),
            ProviderEvent::Image(_) => panic!("unexpected image"),
        }
    }
    assert!(finished);
    assert_eq!(text, "앞🙂Rust 1끝");
    assert_eq!(
        searches,
        [
            "srvtoolu_1 in_progress",
            "srvtoolu_1 running search rust",
            "srvtoolu_1 completed",
            "srvtoolu_2 in_progress",
            "srvtoolu_2 running open https://rust-lang.org/learn",
            "srvtoolu_2 failed",
            "srvtoolu_3 in_progress",
            "srvtoolu_3 running code echo 1",
            "srvtoolu_3 completed",
        ]
    );
    // Character offsets into all text of the response: the cited block follows "앞🙂".
    assert_eq!(
        citations,
        [("https://rust-lang.org".to_owned(), "Rust".to_owned(), 2, 8)]
    );
    // The paused message's delta replaces input but keeps the cache counts; usage accumulates per request.
    assert_eq!(usage, [(25, 3, 5), (25 + 15, 3 + 3, 5 + 4)]);
    {
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].1["max_tokens"], 100);
        assert_eq!(captured[1].1["max_tokens"], 95);
        assert_eq!(
            captured[0].1["tools"],
            json!([{"type":"web_search_20250305","name":"web_search"},
                {"type":"web_fetch_20250910","name":"web_fetch"},
                {"type":"code_execution_20260521","name":"code_execution"}])
        );
        assert_eq!(captured[0].1.get("container"), None);
        assert_eq!(captured[1].1["container"], "container_1");
        let messages = captured[1].1["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], captured[0].1["messages"][0]);
        assert_eq!(
            messages[1],
            json!({"role":"assistant","content":[
            {"type":"text","text":"앞🙂"},
            {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"rust"}},
            {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://rust-lang.org","title":"Rust","encrypted_content":"opaque"}]},
            {"type":"text","text":"Rust 1","citations":[{"type":"web_search_result_location","url":"https://rust-lang.org","title":"Rust","encrypted_index":"idx","cited_text":"Rust"}]},
            {"type":"server_tool_use","id":"srvtoolu_2","name":"web_fetch","input":{"url":"https://rust-lang.org/learn"}},
            {"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_2","content":{"type":"web_fetch_tool_result_error","error_code":"too_many_requests"}},
            {"type":"server_tool_use","id":"srvtoolu_3","name":"bash_code_execution","input":{"command":"echo 1"}},
            {"type":"bash_code_execution_tool_result","tool_use_id":"srvtoolu_3","content":{"type":"bash_code_execution_result","stdout":"1\n","stderr":"","return_code":0,"content":[]}}]})
        );
    }

    // A pause that leaves no output budget finishes instead of resuming.
    let mut exhausted = request("search");
    exhausted.tools = vec![Tool::WebSearch];
    exhausted.max_output_tokens = Some(5);
    assert!(matches!(
        events(provider, exhausted).await.last(),
        Some(Ok(ProviderEvent::Finished(FinishReason::Length)))
    ));
    assert_eq!(captured.lock().unwrap().len(), 3);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn maps_upstream_rejections_and_stream_errors() {
    let fixture = fixture().await;
    let provider = &fixture.provider;
    let Err(error) = infer(provider, request("invalid")).await else {
        panic!("HTTP rejection produced a stream");
    };
    assert!(matches!(error.kind, ErrorKind::InvalidRequest));
    assert_eq!(error.message, "prompt is too long");
    for (model, kind) in [
        ("unauthorized", ErrorKind::CredentialsRejected),
        ("rate-limited", ErrorKind::QuotaExceeded),
        ("out-of-credits", ErrorKind::QuotaExceeded),
    ] {
        let Err(error) = infer(provider, request(model)).await else {
            panic!("HTTP rejection produced a stream");
        };
        assert_eq!(error.kind.as_str(), kind.as_str());
        assert!(!error.message.contains("SECRET"));
    }
    let mut overloaded = events(provider, request("overloaded")).await.into_iter();
    assert!(matches!(
        overloaded.next(),
        Some(Ok(ProviderEvent::TextDelta(_)))
    ));
    assert!(
        matches!(overloaded.next(), Some(Err(error)) if matches!(error.kind, ErrorKind::Upstream) && error.message.contains("overloaded_error"))
    );
    assert!(overloaded.next().is_none());
    fixture.cleanup().await;
}
