use std::sync::Arc;

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use futures_util::StreamExt;
use llmproxy::{
    core::{
        Content, ContentPart, ErrorKind, FinishReason, FunctionDefinition, ImageRequest,
        InferenceRequest, Message, Provider, ProviderEvent, ProviderKind, ProxyError, Role, Tool,
        ToolCall, ToolChoice, UpstreamApi,
    },
    metrics::Metrics,
    network::PublicResolver,
    providers::openai_compatible::OpenAiCompatibleProvider,
    store::PgStore,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Fixture {
    provider: OpenAiCompatibleProvider,
    id: String,
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    schema: String,
}

impl Fixture {
    async fn new(app: Router, api: UpstreamApi) -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        let schema = format!("compatible_test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let options = url
            .parse::<sqlx::postgres::PgConnectOptions>()
            .unwrap()
            .options([("search_path", schema.as_str())]);
        let pool = sqlx::PgPool::connect_with(options).await.unwrap();
        let store = PgStore::new(pool.clone());
        store.migrate().await.unwrap();
        let account = Uuid::new_v4();
        sqlx::query("INSERT INTO accounts(id,label) VALUES ($1,'Compatible fixture')")
            .bind(account)
            .execute(&pool)
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let id = store
            .register_provider(
                account,
                ProviderKind::OpenAiCompatible,
                "Compatible",
                true,
                Some((&url, api)),
                Some("sk-fixture"),
            )
            .await
            .unwrap()
            .id;
        let provider = OpenAiCompatibleProvider::new(
            store,
            reqwest::Client::new(),
            Arc::new(Metrics::default()),
        );
        Self {
            provider,
            id,
            pool,
            admin,
            schema,
        }
    }

    async fn cleanup(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

fn text(value: &str) -> ContentPart {
    ContentPart {
        content: Content::Text(value.into()),
        cache_control: None,
    }
}

fn message(role: Role, content: Vec<ContentPart>) -> Message {
    Message {
        role,
        content,
        tool_calls: vec![],
        tool_call_id: None,
    }
}

/// A conversation that replays a function call and its result.
fn request(model: &str) -> InferenceRequest {
    InferenceRequest {
        model: model.into(),
        messages: vec![
            message(Role::Developer, vec![text("Be brief")]),
            message(
                Role::User,
                vec![
                    ContentPart {
                        cache_control: Some(json!({"type":"ephemeral"})),
                        ..text("Look")
                    },
                    ContentPart {
                        content: Content::Image("https://example.com/plot.png".into()),
                        cache_control: None,
                    },
                ],
            ),
            message(Role::Assistant, vec![text("Checking")]),
            Message {
                tool_calls: vec![ToolCall {
                    id: "call_0".into(),
                    name: "lookup".into(),
                    arguments: "{\"id\":1}".into(),
                }],
                ..message(Role::Assistant, vec![])
            },
            Message {
                tool_call_id: Some("call_0".into()),
                ..message(Role::Tool, vec![text("found")])
            },
        ],
        max_output_tokens: Some(128),
        temperature: Some(0.2),
        top_p: Some(0.9),
        stop: vec!["END".into()],
        tools: vec![
            Tool::WebSearch,
            Tool::Function(FunctionDefinition {
                name: "lookup".into(),
                description: Some("Find".into()),
                parameters: json!({"type":"object"}),
                strict: Some(true),
            }),
        ],
        tool_choice: ToolChoice::Function("lookup".into()),
        cache_control: Some(json!({"type":"ephemeral"})),
        prompt_cache_key: None,
    }
}

async fn events(fixture: &Fixture, model: &str) -> Vec<Result<ProviderEvent, ProxyError>> {
    fixture
        .provider
        .infer(&fixture.id, request(model), CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn chat_completions_map_function_calls_citations_and_trailing_usage() {
    let app = Router::new().route("/v1/chat/completions", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], "Bearer sk-fixture");
        assert_eq!(body, json!({
            "model":"vendor/model","stream":true,"stream_options":{"include_usage":true},
            "messages":[
                {"role":"system","content":"Be brief"},
                {"role":"user","content":[
                    {"type":"text","text":"Look","cache_control":{"type":"ephemeral"}},
                    {"type":"image_url","image_url":{"url":"https://example.com/plot.png"}}
                ]},
                {"role":"assistant","content":"Checking"},
                {"role":"assistant","content":null,"tool_calls":[{"id":"call_0","type":"function","function":{"name":"lookup","arguments":"{\"id\":1}"}}]},
                {"role":"tool","content":"found","tool_call_id":"call_0"}
            ],
            "max_tokens":128,"temperature":0.2,"top_p":0.9,"stop":["END"],"cache_control":{"type":"ephemeral"},
            "web_search_options":{},
            "tools":[{"type":"function","function":{"name":"lookup","description":"Find","parameters":{"type":"object"},"strict":true}}],
            "tool_choice":{"type":"function","function":{"name":"lookup"}}
        }));
        let events = [
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"annotations":[{"type":"url_citation","url_citation":{"url":"https://example.com","title":"Example","start_index":0,"end_index":2}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":""}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"","function":{"name":"","arguments":"{\"id\":2}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_2","type":"function","function":{"name":"lookup"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":15,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4},"cost":0.25}}),
        ];
        let body = events.iter().map(|event| format!("data: {event}\r\n\r\n")).collect::<String>();
        ([("content-type","text/event-stream")], format!(": OPENROUTER PROCESSING\n\n{body}data: [DONE]\n\n"))
    }));
    let fixture = Fixture::new(app, UpstreamApi::ChatCompletions).await;
    let events = events(&fixture, "vendor/model").await;
    assert!(matches!(events.as_slice(), [
        Ok(ProviderEvent::TextDelta(text)),
        Ok(ProviderEvent::Citation { url, start_index: 0, end_index: 2, .. }),
        Ok(ProviderEvent::ToolCallDelta { index: 0, id: Some(first), name: Some(_), .. }),
        Ok(ProviderEvent::ToolCallDelta { index: 0, id: None, name: None, arguments }),
        Ok(ProviderEvent::ToolCallDelta { index: 1, id: Some(second), name: Some(_), .. }),
        Ok(ProviderEvent::Usage(usage)),
        Ok(ProviderEvent::ToolCallDelta { index: 1, id: None, name: None, arguments: empty }),
        Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
    ] if text == "Hi" && url == "https://example.com" && first == "call_1" && second == "call_2"
        && arguments == "{\"id\":2}" && empty == "{}"
        && (usage.input_tokens, usage.cached_tokens, usage.output_tokens, usage.cost_usd) == (15, 4, 3, Some(0.25))));
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn chat_streams_finish_only_with_a_successful_reason() {
    let app = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        match body["model"].as_str().unwrap() {
            "length" => "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "error" => "data: {\"error\":{\"code\":429,\"message\":\"secret\"},\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n",
            "filtered" => "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
            _ => "data: {\"choices\":[{\"delta\":{\"content\":\"par\"}}]}\n\n",
        }
    }));
    let fixture = Fixture::new(app, UpstreamApi::ChatCompletions).await;
    assert!(matches!(
        events(&fixture, "length").await.as_slice(),
        [Ok(ProviderEvent::Finished(FinishReason::Length))]
    ));
    for model in ["error", "filtered", "truncated"] {
        let events = events(&fixture, model).await;
        assert!(
            matches!(events.last(), Some(Err(error)) if matches!(error.kind, ErrorKind::Upstream) && !error.message.contains("secret")),
            "{model}"
        );
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn responses_identify_replayed_items_and_report_cost() {
    let app = Router::new().route("/v1/responses", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], "Bearer sk-fixture");
        assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(body["input"][2], json!({"type":"message","role":"assistant","id":"msg_2","status":"completed","content":[{"type":"output_text","text":"Checking"}]}));
        assert_eq!(body["input"][3], json!({"type":"function_call","id":"fc_3","call_id":"call_0","name":"lookup","arguments":"{\"id\":1}"}));
        assert_eq!(body["input"][4], json!({"type":"function_call_output","call_id":"call_0","output":"found"}));
        format!("data: {}\n\n", json!({"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":1,"cost":0.5}}}))
    }));
    let fixture = Fixture::new(app, UpstreamApi::Responses).await;
    assert!(matches!(
        events(&fixture, "vendor/model").await.as_slice(),
        [Ok(ProviderEvent::Usage(usage)), Ok(ProviderEvent::Finished(FinishReason::Stop))] if usage.cost_usd == Some(0.5)
    ));
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn a_refused_request_does_not_reject_the_api_key() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            (
                StatusCode::from_bytes(body["model"].as_str().unwrap().as_bytes()).unwrap(),
                Json(json!({"error":{"message":"flagged"}})),
            )
        }),
    );
    let fixture = Fixture::new(app, UpstreamApi::ChatCompletions).await;
    for (status, kind) in [
        ("401", ErrorKind::CredentialsRejected),
        ("402", ErrorKind::QuotaExceeded),
        ("403", ErrorKind::InvalidRequest),
        ("429", ErrorKind::QuotaExceeded),
        ("503", ErrorKind::Upstream),
    ] {
        let error = fixture
            .provider
            .infer(&fixture.id, request(status), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind.as_str(), kind.as_str(), "{status}");
        assert_eq!(error.message == "flagged", status == "403");
        let upstream = error.upstream.unwrap();
        assert_eq!(upstream.status.to_string(), status);
        assert_eq!(upstream.body.contains("flagged"), status != "401");
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn images_send_references_to_the_generation_endpoint() {
    let app = Router::new().route("/v1/images/generations", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], "Bearer sk-fixture");
        assert_eq!(body, json!({
            "model":"vendor/image","prompt":"a cat","quality":"high","response_format":"b64_json",
            "input_references":[{"type":"image_url","image_url":{"url":"https://example.com/cat.png"}}]
        }));
        Json(json!({"created":1,"data":[{"b64_json":"Y2F0","media_type":"image/png"}],"usage":{"prompt_tokens":2,"completion_tokens":9,"total_tokens":11,"cost":0.04}}))
    }));
    let fixture = Fixture::new(app, UpstreamApi::Responses).await;
    let image = ImageRequest {
        model: "vendor/image".into(),
        prompt: "a cat".into(),
        images: vec!["https://example.com/cat.png".into()],
        size: None,
        quality: Some("high".into()),
        background: None,
    };
    let events: Vec<_> = fixture
        .provider
        .generate_image(&fixture.id, image, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(matches!(events.as_slice(), [
        Ok(ProviderEvent::Usage(usage)),
        Ok(ProviderEvent::Image(data)),
        Ok(ProviderEvent::Finished(FinishReason::Stop)),
    ] if data == "Y2F0" && (usage.input_tokens, usage.output_tokens, usage.cost_usd) == (2, 9, Some(0.04))));
    fixture.cleanup().await;
}

#[tokio::test]
async fn public_resolver_refuses_names_with_only_local_addresses() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, Router::new()).await.unwrap() });
    reqwest::get(&url).await.unwrap();
    let client = reqwest::Client::builder()
        .dns_resolver(PublicResolver)
        .build()
        .unwrap();
    assert!(client.get(&url).send().await.unwrap_err().is_connect());
}
