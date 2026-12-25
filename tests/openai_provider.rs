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
        InferenceRequest, Message, Provider, ProviderEvent, ProviderKind, Role, ServerToolCall,
        ServerToolStatus, Tool, ToolChoice,
    },
    metrics::Metrics,
    providers::openai::{OpenAiAuth, OpenAiProvider},
    store::PgStore,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Fixture {
    provider: OpenAiProvider,
    id: String,
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    schema: String,
}

impl Fixture {
    async fn new(app: Router) -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        let schema = format!("openai_test_{}", Uuid::new_v4().simple());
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
        sqlx::query("INSERT INTO accounts(id,label) VALUES ($1,'OpenAI fixture')")
            .bind(account)
            .execute(&pool)
            .await
            .unwrap();
        let id = store
            .register_provider(
                account,
                ProviderKind::OpenAi,
                "OpenAI",
                true,
                None,
                Some("sk-fixture"),
            )
            .await
            .unwrap()
            .id;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = OpenAiProvider::new(
            store,
            reqwest::Client::new(),
            OpenAiAuth::ApiKey,
            &url,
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

fn request(model: &str) -> InferenceRequest {
    InferenceRequest {
        model: model.into(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentPart {
                content: Content::Text("Compute".into()),
                cache_control: None,
            }],
            tool_calls: vec![],
            tool_call_id: None,
        }],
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn streams_responses_with_hosted_tools_and_cached_usage() {
    let app = Router::new().route("/v1/responses", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], "Bearer sk-fixture");
        assert!(!headers.contains_key("chatgpt-account-id"));
        assert!(!headers.contains_key("originator"));
        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(body, json!({
            "model":"gpt-test","stream":true,"store":false,"parallel_tool_calls":false,
            "input":[{"type":"message","role":"user","content":[
                {"type":"input_text","text":"Compute"},
                {"type":"input_image","image_url":"https://example.com/plot.png","detail":"auto"}
            ]}],
            "max_output_tokens":128,"temperature":0.2,"top_p":0.9,"prompt_cache_key":"plot",
            "tool_choice":"auto","tools":[{"type":"web_search"},{"type":"code_interpreter","container":{"type":"auto"}},
                {"type":"function","name":"save","parameters":{"type":"object"},"strict":false}]
        }));
        let events = [
            json!({"type":"response.code_interpreter_call.in_progress","item_id":"ci_1"}),
            json!({"type":"response.code_interpreter_call.interpreting","item_id":"ci_1"}),
            json!({"type":"response.output_item.done","item":{"type":"code_interpreter_call","id":"ci_1","status":"completed","code":"print(2)"}}),
            json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"2"}),
            json!({"type":"response.completed","response":{"usage":{"input_tokens":15,"input_tokens_details":{"cached_tokens":4},"output_tokens":3}}}),
        ];
        ([("content-type","text/event-stream")], events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>())
    }));
    let fixture = Fixture::new(app).await;
    let mut input = request("gpt-test");
    input.messages[0].content.push(ContentPart {
        content: Content::Image("https://example.com/plot.png".into()),
        cache_control: None,
    });
    input.max_output_tokens = Some(128);
    input.temperature = Some(0.2);
    input.top_p = Some(0.9);
    input.prompt_cache_key = Some("plot".into());
    input.tools = vec![
        Tool::WebSearch,
        Tool::CodeInterpreter,
        Tool::Function(FunctionDefinition {
            name: "save".into(),
            description: None,
            parameters: json!({"type":"object"}),
            strict: Some(false),
        }),
    ];
    let events: Vec<_> = fixture
        .provider
        .infer(&fixture.id, input, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(matches!(events.as_slice(), [
        Ok(ProviderEvent::ServerTool { status: ServerToolStatus::InProgress, .. }),
        Ok(ProviderEvent::ServerTool { status: ServerToolStatus::Running, .. }),
        Ok(ProviderEvent::ServerTool { id, call: ServerToolCall::CodeInterpreter { code: Some(code) }, status: ServerToolStatus::Completed }),
        Ok(ProviderEvent::TextDelta(text)),
        Ok(ProviderEvent::Usage(usage)),
        Ok(ProviderEvent::Finished(FinishReason::Stop))
    ] if id == "ci_1" && code == "print(2)" && text == "2" && (usage.input_tokens, usage.cached_tokens, usage.output_tokens) == (15, 4, 3)));
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn maps_http_errors_before_streaming_and_only_forwards_invalid_requests() {
    let app = Router::new().route(
        "/v1/responses",
        post(|Json(body): Json<Value>| async move {
            let status =
                StatusCode::from_bytes(body["model"].as_str().unwrap().as_bytes()).unwrap();
            (
                status,
                Json(json!({"error":{"message":"upstream explanation"}})),
            )
        }),
    );
    let fixture = Fixture::new(app).await;
    for (status, kind) in [
        ("400", ErrorKind::InvalidRequest),
        ("401", ErrorKind::CredentialsRejected),
        ("403", ErrorKind::CredentialsRejected),
        ("429", ErrorKind::QuotaExceeded),
        ("500", ErrorKind::Upstream),
    ] {
        let error = fixture
            .provider
            .infer(&fixture.id, request(status), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind.as_str(), kind.as_str());
        assert_eq!(
            error.message.contains("upstream explanation"),
            status == "400"
        );
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL PostgreSQL"]
async fn images_use_the_api_key_and_reject_invalid_credentials_before_streaming() {
    let app = Router::new()
        .route(
            "/v1/images/generations",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer sk-fixture");
                assert!(!headers.contains_key("x-codex-image-turn-id"));
                assert_eq!(
                    body,
                    json!({"model":"gpt-image-2","prompt":"a cat","quality":"high"})
                );
                Json(json!({"data":[{"b64_json":"Y2F0"}]}))
            }),
        )
        .route(
            "/v1/images/edits",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(
                    body["images"],
                    json!([{"image_url":"https://example.com/image.png"}])
                );
                StatusCode::FORBIDDEN
            }),
        );
    let fixture = Fixture::new(app).await;
    let image = |images| ImageRequest {
        model: "gpt-image-2".into(),
        prompt: "a cat".into(),
        images,
        size: None,
        quality: Some("high".into()),
        background: None,
    };
    let mut stream = fixture
        .provider
        .generate_image(&fixture.id, image(vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(stream.next().await, Some(Ok(ProviderEvent::Image(data))) if data == "Y2F0"));
    let edit = image(vec!["https://example.com/image.png".into()]);
    let error = fixture
        .provider
        .generate_image(&fixture.id, edit, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(error.kind, ErrorKind::CredentialsRejected));
    fixture.cleanup().await;
}
