mod common;

use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use llmproxy::{
    api::{self, ApiState},
    core::{
        Content, ContentPart, ErrorKind, EventStream, FinishReason, InferenceRequest, Provider,
        ProviderEvent, ProviderKind, ProxyError, Usage,
    },
    gateway::{ConfiguredPolicy, Gateway},
    management::{ManagementJwt, ManagementState, oauth::OAuthManager, router},
    metrics::Metrics,
    providers::{claude::ClaudeAuth, codex::CodexAuth},
    store::PgStore,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

struct Fixture {
    app: Router,
    replica: Router,
    metrics: [Arc<Metrics>; 2],
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

struct FakeProvider;

#[async_trait]
impl Provider for FakeProvider {
    async fn infer(
        &self,
        _: &str,
        request: InferenceRequest,
        _: CancellationToken,
    ) -> Result<EventStream, ProxyError> {
        let fail = request
            .messages
            .iter()
            .any(|message| matches!(message.content.as_slice(), [ContentPart { content: Content::Text(text), .. }] if text == "fail"));
        Ok(Box::pin(futures_util::stream::iter([
            Ok(ProviderEvent::TextDelta(request.model)),
            Ok(ProviderEvent::Usage(Usage {
                input_tokens: 10,
                cached_tokens: 4,
                output_tokens: 3,
                cost_usd: Some(0.5),
            })),
            if fail {
                Err(ProxyError::new(
                    ErrorKind::Upstream,
                    "Controlled provider failure",
                ))
            } else {
                Ok(ProviderEvent::Finished(FinishReason::Stop))
            },
        ])))
    }
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL is required");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("management_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query(&search_path).execute(connection).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        let store = PgStore::new(pool.clone());
        store.migrate().await.unwrap();
        let client = reqwest::Client::new();
        let oauth = Arc::new(OAuthManager::new(
            store.clone(),
            CodexAuth::new(client.clone(), "http://127.0.0.1:1".into()),
            ClaudeAuth::new(client, "http://127.0.0.1:1/token".into()),
        ));
        let metrics = [Arc::new(Metrics::default()), Arc::new(Metrics::default())];
        let [api, replica] = metrics.each_ref().map(|metrics| {
            let provider: Arc<dyn Provider> = Arc::new(FakeProvider);
            let gateway = Arc::new(Gateway::new(
                store.clone(),
                HashMap::from([(ProviderKind::Codex, provider)]),
                Arc::new(ConfiguredPolicy),
                metrics.clone(),
                4,
                Duration::from_secs(10),
            ));
            api::router(ApiState {
                gateway,
                store: store.clone(),
                metrics: metrics.clone(),
            })
        });
        let app = router(
            ManagementState::new(
                store,
                oauth,
                true,
                ManagementJwt::new(common::JWT_SECRET).unwrap(),
            ),
            Some("https://dashboard.example.test".parse().unwrap()),
        )
        .merge(api);
        Self {
            app,
            replica,
            metrics,
            pool,
            admin,
            schema,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("X-LLMProxy-Management", "1");
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, headers, value)
    }

    async fn code(&self) -> String {
        sqlx::query_scalar(include_str!("../scripts/issue-signup-code.sql"))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn infer(
        &self,
        replica: bool,
        path: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let app = if replica { &self.replica } else { &self.app };
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn signup(&self, email: &str, code: &str) -> (StatusCode, Value) {
        let (status, _, body) = self.request(Method::POST, "/management/accounts", None,
            json!({"email":email,"password":"a sufficiently long password","label":"Test account","signup_code":code})).await;
        (status, body)
    }

    async fn login(&self, email: &str) -> String {
        let (status, headers, body) = self
            .request(
                Method::POST,
                "/management/sessions",
                None,
                json!({"email":email,"password":"a sufficiently long password"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers["cache-control"], "no-store");
        assert!(body.get("token").is_none());
        let cookie = headers["set-cookie"].to_str().unwrap();
        for flag in [
            "HttpOnly",
            "SameSite=Strict",
            "Secure",
            "Path=/management",
            "Max-Age=34560000",
        ] {
            assert!(cookie.contains(flag), "{cookie}");
        }
        cookie.split(';').next().unwrap().to_owned()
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to disposable PostgreSQL"]
async fn signup_codes_password_login_and_account_isolation() {
    let fixture = Fixture::new().await;
    for origin in [
        "https://dashboard.example.test",
        "https://untrusted.example.test",
    ] {
        let response = fixture
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/management/providers")
                    .header("origin", origin)
                    .header("access-control-request-method", "POST")
                    .header(
                        "access-control-request-headers",
                        "content-type,x-llmproxy-management",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        if origin == "https://dashboard.example.test" {
            assert_eq!(response.headers()["access-control-allow-origin"], origin);
            assert_eq!(
                response.headers()["access-control-allow-credentials"],
                "true"
            );
            assert!(
                response.headers()["access-control-allow-headers"]
                    .to_str()
                    .unwrap()
                    .contains("x-llmproxy-management")
            );
        } else {
            assert!(
                !response
                    .headers()
                    .contains_key("access-control-allow-origin")
            );
        }
    }
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/management/account")
                .header("origin", "https://dashboard.example.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "https://dashboard.example.test"
    );
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/v1/responses")
                .header("origin", "https://dashboard.example.test")
                .header("access-control-request-method", "POST")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-origin")
    );

    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/management/accounts")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        fixture.signup("one@example.com", "wrong-code").await.0,
        StatusCode::UNAUTHORIZED
    );

    let code = fixture.code().await;
    let (status, account) = fixture.signup(" One@Example.COM ", &code).await;
    assert_eq!(status, StatusCode::CREATED, "{account}");
    assert_eq!(account["email"], "one@example.com");
    assert!(account.get("token").is_none());
    let account_id = Uuid::parse_str(account["id"].as_str().unwrap()).unwrap();
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(account_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert!(hash.starts_with("$argon2id$"));
    assert!(!hash.contains("sufficiently"));
    assert_eq!(
        fixture.signup("other@example.com", &code).await.0,
        StatusCode::UNAUTHORIZED
    );

    let reusable = fixture.code().await;
    assert_eq!(
        fixture.signup("one@example.com", &reusable).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        fixture.signup("two@example.com", &reusable).await.0,
        StatusCode::CREATED
    );
    let shared = fixture.code().await;
    let (first, second) = tokio::join!(
        fixture.signup("race1@example.com", &shared),
        fixture.signup("race2@example.com", &shared)
    );
    assert!(
        (first.0 == StatusCode::CREATED && second.0 == StatusCode::UNAUTHORIZED)
            || (second.0 == StatusCode::CREATED && first.0 == StatusCode::UNAUTHORIZED)
    );

    assert_eq!(
        fixture
            .request(
                Method::POST,
                "/management/sessions",
                None,
                json!({"email":"one@example.com","password":"incorrect password"})
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        fixture
            .request(Method::GET, "/management/account", None, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let cookie = fixture.login("ONE@example.com").await;
    let other_cookie = fixture.login("two@example.com").await;
    let token = cookie.strip_prefix("llmproxy_session=").unwrap();
    let claims: Value = jsonwebtoken::dangerous::insecure_decode_claims(token).unwrap();
    assert_eq!(claims["sub"], account["id"]);
    assert_eq!(claims["login_generation"], 0);
    assert!(claims.get("exp").is_none());
    let (message, signature) = cookie.rsplit_once('.').unwrap();
    let changed = if signature.starts_with('A') { 'B' } else { 'A' };
    let wrong_key =
        common::management_token(account_id, b"another independent fixture signing key");
    for invalid in [
        format!("{message}.{changed}{}", &signature[1..]),
        format!("llmproxy_session={wrong_key}"),
    ] {
        assert_eq!(
            fixture
                .request(
                    Method::GET,
                    "/management/account",
                    Some(&invalid),
                    Value::Null
                )
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        fixture
            .request(
                Method::PATCH,
                "/management/account",
                Some(&cookie),
                json!({"label":"Renamed"})
            )
            .await
            .2["label"],
        "Renamed"
    );

    let mut tokens = Vec::new();
    for label in ["first", "second"] {
        let (status, _, token) = fixture
            .request(
                Method::POST,
                "/management/api-tokens",
                Some(&cookie),
                json!({"label":label}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{token}");
        tokens.push(token);
    }
    let listed = fixture
        .request(
            Method::GET,
            "/management/api-tokens",
            Some(&cookie),
            Value::Null,
        )
        .await
        .2;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert!(
        !listed
            .to_string()
            .contains(tokens[0]["token"].as_str().unwrap())
    );
    assert_eq!(
        fixture
            .request(
                Method::GET,
                "/management/api-tokens",
                Some(&other_cookie),
                Value::Null
            )
            .await
            .2,
        json!([])
    );
    let secret = tokens[0]["token"].as_str().unwrap();
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/management/account")
                .header("authorization", format!("Bearer {secret}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let token_id = tokens[0]["id"].as_str().unwrap();
    assert_eq!(
        fixture
            .request(
                Method::DELETE,
                &format!("/management/api-tokens/{token_id}"),
                Some(&other_cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request(
                Method::DELETE,
                &format!("/management/api-tokens/{token_id}"),
                Some(&cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        fixture
            .request(
                Method::DELETE,
                &format!("/management/api-tokens/{token_id}"),
                Some(&cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert!(
        PgStore::new(fixture.pool.clone())
            .authenticate_token(&Sha256::digest(secret.as_bytes()))
            .await
            .unwrap()
            .is_none()
    );

    let (status, headers, _) = fixture
        .request(
            Method::DELETE,
            "/management/session",
            Some(&cookie),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        headers["set-cookie"],
        "llmproxy_session=; Path=/management; HttpOnly; SameSite=Strict; Max-Age=0; Secure"
    );
    assert_eq!(
        fixture
            .request(
                Method::GET,
                "/management/account",
                Some(&cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let cookie = fixture.login("one@example.com").await;
    assert_eq!(
        fixture
            .request(
                Method::GET,
                "/management/account",
                Some(&cookie),
                Value::Null
            )
            .await
            .2["id"],
        account["id"]
    );
    sqlx::query("UPDATE accounts SET enabled=false WHERE id=$1")
        .bind(account_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .request(
                Method::GET,
                "/management/account",
                Some(&cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        fixture
            .request(
                Method::POST,
                "/management/sessions",
                None,
                json!({"email":"one@example.com","password":"a sufficiently long password"})
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to disposable PostgreSQL"]
async fn provider_configuration_atomic_routing_and_per_token_history() {
    let fixture = Fixture::new().await;
    fixture
        .signup("routes@example.com", &fixture.code().await)
        .await;
    fixture
        .signup("foreign@example.com", &fixture.code().await)
        .await;
    let cookie = fixture.login("routes@example.com").await;
    let foreign_cookie = fixture.login("foreign@example.com").await;
    let (status, _, provider) = fixture
        .request(
            Method::POST,
            "/management/providers",
            Some(&cookie),
            json!({"kind":"codex","label":"Main"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{provider}");
    assert_eq!(provider["authenticated"], false);
    let provider_id = provider["id"].as_str().unwrap();
    assert_eq!(
        fixture
            .request(
                Method::GET,
                &format!("/management/providers/{provider_id}"),
                Some(&foreign_cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request(
                Method::PATCH,
                &format!("/management/providers/{provider_id}"),
                Some(&foreign_cookie),
                json!({"enabled":false})
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request(
                Method::PATCH,
                &format!("/management/providers/{provider_id}"),
                Some(&cookie),
                json!({"kind":"claude"})
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        fixture
            .request(
                Method::PATCH,
                &format!("/management/providers/{provider_id}"),
                Some(&cookie),
                json!({"enabled":false,"label":"Paused"})
            )
            .await
            .2["enabled"],
        false
    );
    fixture
        .request(
            Method::PATCH,
            &format!("/management/providers/{provider_id}"),
            Some(&cookie),
            json!({"enabled":true}),
        )
        .await;
    let mapping = json!({"strategy":"priority","routes":[{"model":"chat","provider_id":provider_id,"upstream_model":"upstream","priority":2}]});
    assert_eq!(
        fixture
            .request(
                Method::PUT,
                "/management/routing",
                Some(&cookie),
                mapping.clone()
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        fixture
            .request(
                Method::GET,
                "/management/routing",
                Some(&cookie),
                Value::Null
            )
            .await
            .2,
        mapping
    );
    assert_eq!(
        fixture
            .request(
                Method::PUT,
                "/management/routing",
                Some(&foreign_cookie),
                mapping.clone()
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let invalid = json!({"strategy":"least_used","routes":[{"model":"chat","provider_id":"missing","upstream_model":"x","priority":0}]});
    assert_eq!(
        fixture
            .request(Method::PUT, "/management/routing", Some(&cookie), invalid)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request(
                Method::GET,
                "/management/routing",
                Some(&cookie),
                Value::Null
            )
            .await
            .2,
        mapping
    );
    let duplicate = json!({"strategy":"least_used","routes":[mapping["routes"][0].clone(),mapping["routes"][0].clone()]});
    assert_eq!(
        fixture
            .request(Method::PUT, "/management/routing", Some(&cookie), duplicate)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    let mut tokens = Vec::new();
    for label in ["client one", "client two"] {
        let token = fixture
            .request(
                Method::POST,
                "/management/api-tokens",
                Some(&cookie),
                json!({"label":label}),
            )
            .await
            .2;
        tokens.push(token);
    }
    let first_token = tokens[0]["token"].as_str().unwrap();
    let second_token = tokens[1]["token"].as_str().unwrap();
    let first_id = tokens[0]["id"].as_str().unwrap();
    let second_id = tokens[1]["id"].as_str().unwrap();

    // Both gateways were constructed before any account, provider, or route existed.
    let (status, response) = fixture
        .infer(
            true,
            "/v1/chat/completions",
            first_token,
            json!({"model":"chat","messages":[{"role":"user","content":"hello"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "upstream");
    let (status, response) = fixture
        .infer(
            false,
            "/v1/responses",
            second_token,
            json!({"model":"chat","input":"fail"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{response}");

    let (status, _, secondary) = fixture
        .request(
            Method::POST,
            "/management/providers",
            Some(&cookie),
            json!({"kind":"codex","label":"Secondary"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{secondary}");
    let secondary_id = secondary["id"].as_str().unwrap();
    let mut mapping = json!({"strategy":"priority","routes":[
        {"model":"chat","provider_id":provider_id,"upstream_model":"upstream","priority":2},
        {"model":"chat","provider_id":secondary_id,"upstream_model":"secondary","priority":1}
    ]});
    assert_eq!(
        fixture
            .request(
                Method::PUT,
                "/management/routing",
                Some(&cookie),
                mapping.clone()
            )
            .await
            .0,
        StatusCode::OK
    );
    let (status, response) = fixture
        .infer(
            false,
            "/v1/responses",
            first_token,
            json!({"model":"chat","input":"hello"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["output"][0]["content"][0]["text"], "secondary");

    mapping["strategy"] = json!("least_used");
    mapping["routes"][0]["priority"] = json!(0);
    assert_eq!(
        fixture
            .request(
                Method::PUT,
                "/management/routing",
                Some(&cookie),
                mapping.clone()
            )
            .await
            .0,
        StatusCode::OK
    );
    let (status, response) = fixture
        .infer(
            true,
            "/v1/chat/completions",
            second_token,
            json!({"model":"chat","messages":[{"role":"user","content":"hello"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "secondary");

    mapping["strategy"] = json!("priority");
    mapping["routes"][0]["priority"] = json!(2);
    assert_eq!(
        fixture
            .request(Method::PUT, "/management/routing", Some(&cookie), mapping)
            .await
            .0,
        StatusCode::OK
    );
    sqlx::query("INSERT INTO provider_quota(provider_id,window_key,observed_at,remaining_fraction,resets_at,login_generation) VALUES($1,'five-hour',now(),0,now()+interval '1 hour',0)")
        .bind(secondary_id).execute(&fixture.pool).await.unwrap();
    let (status, response) = fixture
        .infer(
            false,
            "/v1/responses",
            first_token,
            json!({"model":"chat","input":"hello"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["output"][0]["content"][0]["text"], "upstream");

    assert_eq!(
        fixture
            .request(
                Method::PATCH,
                &format!("/management/providers/{provider_id}"),
                Some(&cookie),
                json!({"enabled":false})
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        fixture
            .infer(
                true,
                "/v1/responses",
                first_token,
                json!({"model":"chat","input":"hello"})
            )
            .await
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        fixture
            .request(
                Method::PATCH,
                &format!("/management/providers/{secondary_id}"),
                Some(&cookie),
                json!({"enabled":false})
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        fixture
            .infer(
                false,
                "/v1/responses",
                second_token,
                json!({"model":"chat","input":"hello"})
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request(
                Method::DELETE,
                &format!("/management/api-tokens/{second_id}"),
                Some(&cookie),
                Value::Null
            )
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        fixture
            .infer(
                false,
                "/v1/responses",
                second_token,
                json!({"model":"chat","input":"hello"})
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    for (replica, provider, token_id, outcome) in [
        (1, provider_id, first_id, "succeeded"),
        (0, provider_id, second_id, "failed"),
        (0, secondary_id, first_id, "succeeded"),
        (1, secondary_id, second_id, "succeeded"),
        (0, provider_id, first_id, "succeeded"),
    ] {
        let metrics = fixture.metrics[replica].render().unwrap();
        assert!(
            metrics
                .lines()
                .any(|line| line.starts_with("llmproxy_requests_total{")
                    && line.contains(&format!("provider=\"{provider}\""))
                    && line.contains(&format!("api_token_id=\"{token_id}\""))
                    && line.contains(&format!("outcome=\"{outcome}\""))
                    && line.ends_with(" 1")),
            "{metrics}"
        );
    }
    for (replica, token_id, error) in [
        (0, second_id, "model_not_found"),
        (1, first_id, "quota_exceeded"),
    ] {
        let metrics = fixture.metrics[replica].render().unwrap();
        let rejected: Vec<_> = metrics
            .lines()
            .filter(|line| line.starts_with("llmproxy_rejected_requests_total{"))
            .collect();
        assert_eq!(rejected.len(), 1, "{metrics}");
        assert!(
            rejected[0].contains(&format!("api_token_id=\"{token_id}\"")),
            "{metrics}"
        );
        assert!(
            rejected[0].contains(&format!("error_kind=\"{error}\"")),
            "{metrics}"
        );
        assert!(rejected[0].ends_with(" 1"), "{metrics}");
        assert!(!metrics.contains(first_token) && !metrics.contains(second_token));
    }

    let rows: Vec<(String, String, Uuid, String)> = sqlx::query_as(
        "SELECT provider_id,upstream_model,api_token_id,outcome FROM requests ORDER BY started_at",
    )
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    let first_uuid = Uuid::parse_str(first_id).unwrap();
    let second_uuid = Uuid::parse_str(second_id).unwrap();
    assert_eq!(
        rows,
        vec![
            (
                provider_id.into(),
                "upstream".into(),
                first_uuid,
                "succeeded".into()
            ),
            (
                provider_id.into(),
                "upstream".into(),
                second_uuid,
                "failed".into()
            ),
            (
                secondary_id.into(),
                "secondary".into(),
                first_uuid,
                "succeeded".into()
            ),
            (
                secondary_id.into(),
                "secondary".into(),
                second_uuid,
                "succeeded".into()
            ),
            (
                provider_id.into(),
                "upstream".into(),
                first_uuid,
                "succeeded".into()
            ),
        ]
    );
    for (index, token_id) in [first_id, second_id].iter().enumerate() {
        let path = format!("/management/api-tokens/{token_id}/metrics");
        assert_eq!(
            fixture
                .request(Method::GET, &path, Some(&foreign_cookie), Value::Null)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let (status, _, metrics) = fixture
            .request(Method::GET, &path, Some(&cookie), Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "{metrics}");
        let count = if index == 0 { 3 } else { 2 };
        assert_eq!(metrics["request_count"], count);
        assert_eq!(metrics["input_tokens"], count * 10);
        assert_eq!(metrics["output_tokens"], count * 3);
        assert_eq!(metrics["cached_tokens"], count * 4);
        assert_eq!(metrics["cost_usd"], f64::from(count) * 0.5);
        assert_eq!(
            metrics["succeeded_requests"],
            if index == 0 { 3 } else { 1 }
        );
        assert_eq!(metrics["failed_requests"], if index == 1 { 1 } else { 0 });
        assert_eq!(metrics["running_requests"], 0);
        assert_eq!(metrics["missing_usage_requests"], 0);
        assert!(metrics["mean_execution_latency_ms"].as_f64().unwrap() >= 0.0);
        assert!(metrics["last_request_at"].is_string());
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to disposable PostgreSQL"]
async fn compatible_providers_store_a_validated_endpoint() {
    let fixture = Fixture::new().await;
    fixture
        .signup("compatible@example.com", &fixture.code().await)
        .await;
    let cookie = fixture.login("compatible@example.com").await;
    let create = async |body: Value| {
        fixture
            .request(Method::POST, "/management/providers", Some(&cookie), body)
            .await
    };
    for mut body in [
        json!({"kind":"openai_compatible","label":"x"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"https://example.com/v1"}),
        json!({"kind":"openai","label":"x","base_url":"https://example.com/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"ftp://example.com","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"https://u:p@example.com","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"https://example.com?a=b","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"https://example.com","api":"grpc"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://localhost:8000/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://2130706433/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://192.168.0.1/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://100.64.0.1/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://169.254.169.254/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://[::1]/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://[fd00::1]/v1","api":"responses"}),
        json!({"kind":"openai_compatible","label":"x","base_url":"http://[::ffff:10.0.0.1]/v1","api":"responses"}),
    ] {
        body["api_key"] = json!("sk-router");
        let (status, _, response) = create(body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} {response}");
    }
    let (status, _, provider) = create(json!({"kind":"openai_compatible","label":"Router","base_url":" https://example.com/v1/ ","api":"chat_completions","api_key":"sk-router"})).await;
    assert_eq!(status, StatusCode::CREATED, "{provider}");
    assert_eq!(provider["base_url"], "https://example.com/v1");
    let id = provider["id"].as_str().unwrap();
    let path = format!("/management/providers/{id}");
    sqlx::query(
        "UPDATE provider_instances SET rejected_login_generation=login_generation WHERE id=$1",
    )
    .bind(id)
    .execute(&fixture.pool)
    .await
    .unwrap();
    for (patch, base_url, api, rejected) in [
        (
            json!({"api":"responses"}),
            "https://example.com/v1",
            "responses",
            true,
        ),
        (
            json!({"base_url":"http://8.8.8.8/v1"}),
            "http://8.8.8.8/v1",
            "responses",
            false,
        ),
    ] {
        let (status, _, provider) = fixture
            .request(Method::PATCH, &path, Some(&cookie), patch)
            .await;
        assert_eq!(status, StatusCode::OK, "{provider}");
        assert_eq!(
            provider,
            json!({"id":id,"kind":"openai_compatible","base_url":base_url,"api":api,"label":"Router","enabled":true,"authenticated":true,"credentials_rejected":rejected})
        );
    }
    let (_, _, codex) = create(json!({"kind":"codex","label":"Codex"})).await;
    let (status, _, _) = fixture
        .request(
            Method::PATCH,
            &format!("/management/providers/{}", codex["id"].as_str().unwrap()),
            Some(&cookie),
            json!({"api":"responses"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = fixture
        .request(
            Method::PATCH,
            &path,
            Some(&cookie),
            json!({"base_url":"http://10.0.0.1/v1"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to disposable PostgreSQL"]
async fn api_keys_are_write_only_and_kind_specific() {
    let fixture = Fixture::new().await;
    fixture
        .signup("keys@example.com", &fixture.code().await)
        .await;
    fixture
        .signup("foreign-keys@example.com", &fixture.code().await)
        .await;
    let cookie = fixture.login("keys@example.com").await;
    let foreign_cookie = fixture.login("foreign-keys@example.com").await;
    let mut ids = HashMap::new();
    for (kind, key) in [
        ("anthropic", Some(" sk-initial\n")),
        ("openai", Some(" sk-initial\n")),
        ("codex", None),
    ] {
        let (status, _, provider) = fixture
            .request(
                Method::POST,
                "/management/providers",
                Some(&cookie),
                json!({"kind":kind,"label":kind,"api_key":key}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{provider}");
        assert_eq!(provider["authenticated"], key.is_some());
        let id = provider["id"].as_str().unwrap().to_owned();
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT access_token FROM provider_credentials WHERE provider_id=$1",
        )
        .bind(&id)
        .fetch_optional(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(stored.as_deref(), key.map(str::trim));
        ids.insert(kind, id);
    }
    for kind in ["anthropic", "openai"] {
        let id = &ids[kind];
        let key_path = format!("/management/providers/{id}/api-key");
        sqlx::query(
            "UPDATE provider_instances SET rejected_login_generation=login_generation WHERE id=$1",
        )
        .bind(id)
        .execute(&fixture.pool)
        .await
        .unwrap();
        for key in [" sk-first\n", "sk-second"] {
            let (status, _, provider) = fixture
                .request(
                    Method::PUT,
                    &key_path,
                    Some(&cookie),
                    json!({"api_key":key}),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{provider}");
            assert_eq!(
                provider,
                json!({"id":id,"kind":kind,"label":kind,"enabled":true,"authenticated":true,"credentials_rejected":false})
            );
            let stored: String = sqlx::query_scalar(
                "SELECT access_token FROM provider_credentials WHERE provider_id=$1",
            )
            .bind(id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert_eq!(stored, key.trim());
        }
    }
    let (_, _, providers) = fixture
        .request(
            Method::GET,
            "/management/providers",
            Some(&cookie),
            Value::Null,
        )
        .await;
    for provider in providers
        .as_array()
        .unwrap()
        .iter()
        .filter(|provider| provider["kind"] != "codex")
    {
        assert_eq!(provider["authenticated"], true);
        assert_eq!(provider["credentials_rejected"], false);
    }
    assert!(!providers.to_string().contains("sk-"));
    let key_path = format!("/management/providers/{}/api-key", ids["openai"]);
    for (method, path, cookie, body, status, message) in [
        (
            Method::POST,
            "/management/providers".to_owned(),
            &cookie,
            json!({"kind":"openai","label":"x"}),
            StatusCode::BAD_REQUEST,
            "API-key providers, and only those, require api_key",
        ),
        (
            Method::POST,
            "/management/providers".to_owned(),
            &cookie,
            json!({"kind":"codex","label":"x","api_key":"sk-wrong-kind"}),
            StatusCode::BAD_REQUEST,
            "API-key providers, and only those, require api_key",
        ),
        (
            Method::POST,
            "/management/providers".to_owned(),
            &cookie,
            json!({"kind":"openai","label":"x","api_key":"has space"}),
            StatusCode::BAD_REQUEST,
            "API key must contain 1 to 1024 printable ASCII characters",
        ),
        (
            Method::PUT,
            key_path.clone(),
            &cookie,
            json!({"api_key":"has space"}),
            StatusCode::BAD_REQUEST,
            "API key must contain 1 to 1024 printable ASCII characters",
        ),
        (
            Method::PUT,
            format!("/management/providers/{}/api-key", ids["codex"]),
            &cookie,
            json!({"api_key":"sk-wrong-kind"}),
            StatusCode::BAD_REQUEST,
            "This provider does not accept an API key",
        ),
        (
            Method::PUT,
            key_path.clone(),
            &foreign_cookie,
            json!({"api_key":"sk-foreign"}),
            StatusCode::NOT_FOUND,
            "Provider not found",
        ),
        (
            Method::POST,
            format!("/management/providers/{}/logins", ids["openai"]),
            &cookie,
            Value::Null,
            StatusCode::BAD_REQUEST,
            "This provider uses an API key instead of a login",
        ),
    ] {
        let (actual, _, body) = fixture.request(method, &path, Some(cookie), body).await;
        assert_eq!(
            (actual, body["error"]["message"].as_str()),
            (status, Some(message)),
            "{path}"
        );
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to disposable PostgreSQL"]
async fn usage_series_buckets_by_local_time_and_fills_gaps() {
    let fixture = Fixture::new().await;
    fixture
        .signup("usage@example.com", &fixture.code().await)
        .await;
    fixture
        .signup("foreign-usage@example.com", &fixture.code().await)
        .await;
    let cookie = fixture.login("usage@example.com").await;
    let foreign_cookie = fixture.login("foreign-usage@example.com").await;
    let mut tokens = Vec::new();
    for cookie in [&cookie, &cookie, &foreign_cookie] {
        let (status, _, token) = fixture
            .request(
                Method::POST,
                "/management/api-tokens",
                Some(cookie),
                json!({"label":"usage"}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{token}");
        tokens.push(token["id"].as_str().unwrap().parse::<Uuid>().unwrap());
    }
    let account_id: Uuid =
        sqlx::query_scalar("SELECT id FROM accounts WHERE email='usage@example.com'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO provider_instances(id,account_id,kind,label) VALUES('usage',$1,'codex','Usage')")
        .bind(account_id).execute(&fixture.pool).await.unwrap();
    // Asia/Kolkata midnight is 18:30 UTC, so UTC day or hour buckets would merge these two requests.
    let midnight: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT date_trunc('day',now(),'Asia/Kolkata')")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    for (token, offset, input, cached, output, cost) in [
        (tokens[0], -1, 10, Some(4), 3, Some(0.5)),
        (tokens[1], 1, 20, None, 5, None),
    ] {
        sqlx::query("INSERT INTO requests(id,account_id,api_token_id,requested_model,provider_id,upstream_model,started_at,deadline_at,outcome,input_tokens,cached_tokens,output_tokens,cost_usd) \
            VALUES($1,$2,$3,'test','usage','test',$4,$4,'succeeded',$5,$6,$7,$8)")
            .bind(Uuid::new_v4()).bind(account_id).bind(token)
            .bind(midnight + chrono::Duration::minutes(offset))
            .bind(input as i64).bind(cached).bind(output as i64).bind(cost)
            .execute(&fixture.pool).await.unwrap();
    }
    let series = |query: String| {
        let fixture = &fixture;
        let cookie = &cookie;
        async move {
            let (status, _, body) = fixture
                .request(
                    Method::GET,
                    &format!("/management/usage?{query}"),
                    Some(cookie),
                    Value::Null,
                )
                .await;
            (status, body)
        }
    };
    for (granularity, len, step) in [
        ("day", 30, chrono::Duration::days(1)),
        ("hour", 48, chrono::Duration::hours(1)),
    ] {
        let (status, body) =
            series(format!("time_zone=Asia/Kolkata&granularity={granularity}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let buckets = body.as_array().unwrap();
        assert_eq!(buckets.len(), len);
        let at = |start: chrono::DateTime<chrono::Utc>| {
            buckets
                .iter()
                .find(|bucket| {
                    serde_json::from_value::<chrono::DateTime<chrono::Utc>>(bucket["start"].clone())
                        .unwrap()
                        == start
                })
                .unwrap()
        };
        assert_eq!(
            at(midnight - step),
            &json!({"start":at(midnight - step)["start"],"request_count":1,"input_tokens":10,"cached_tokens":4,"output_tokens":3,"cost_usd":0.5})
        );
        assert_eq!(
            at(midnight),
            &json!({"start":at(midnight)["start"],"request_count":1,"input_tokens":20,"cached_tokens":0,"output_tokens":5,"cost_usd":0.0})
        );
        assert_eq!(
            buckets[0],
            json!({"start":buckets[0]["start"],"request_count":0,"input_tokens":0,"cached_tokens":0,"output_tokens":0,"cost_usd":0.0})
        );
    }
    let (status, body) = series(format!(
        "time_zone=Asia/Kolkata&granularity=day&token_id={}",
        tokens[1]
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let counts: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|bucket| bucket["input_tokens"].as_i64().unwrap())
        .collect();
    assert_eq!(counts.iter().sum::<i64>(), 20);
    assert_eq!(counts.last(), Some(&20));
    // Provider and model are plain account-scoped filters: unmatched values give empty buckets.
    for (filter, total) in [
        ("provider_id=usage&upstream_model=test", 30),
        ("provider_id=other", 0),
        ("upstream_model=other", 0),
    ] {
        let (status, body) =
            series(format!("time_zone=Asia/Kolkata&granularity=day&{filter}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sum: i64 = body
            .as_array()
            .unwrap()
            .iter()
            .map(|bucket| bucket["input_tokens"].as_i64().unwrap())
            .sum();
        assert_eq!(sum, total, "{filter}");
    }
    for (query, status, message) in [
        (
            format!(
                "time_zone=Asia/Kolkata&granularity=day&token_id={}",
                tokens[2]
            ),
            StatusCode::NOT_FOUND,
            "API token not found",
        ),
        (
            "time_zone=Asia/Kolkata&granularity=week".into(),
            StatusCode::BAD_REQUEST,
            "Invalid usage query",
        ),
        (
            "time_zone=Mars/Olympus&granularity=day".into(),
            StatusCode::BAD_REQUEST,
            "Invalid time zone",
        ),
    ] {
        let (actual, body) = series(query.clone()).await;
        assert_eq!(
            (actual, body["error"]["message"].as_str()),
            (status, Some(message)),
            "{query}"
        );
    }
    fixture.cleanup().await;
}
