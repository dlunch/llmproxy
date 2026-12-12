use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use axum::{
    Json,
    extract::{FromRequestParts, Request, State, rejection::JsonRejection},
    http::{HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ManagementState, read_json};
use crate::{
    core::{ErrorKind, ProxyError},
    store::management::ManagedAccount,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SignupRequest {
    email: String,
    password: String,
    label: String,
    signup_code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoginRequest {
    email: String,
    password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    account: ManagedAccount,
}

pub struct ManagementJwt {
    encoding: EncodingKey,
    decoding: DecodingKey,
    validation: Validation,
}

impl ManagementJwt {
    pub fn new(secret: &[u8]) -> Result<Self, Box<dyn std::error::Error>> {
        if secret.len() < 32 {
            return Err("MANAGEMENT_JWT_SECRET must contain at least 32 bytes for HS256".into());
        }
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_required_spec_claims(&["sub"]);
        validation.validate_exp = false;
        Ok(Self {
            encoding: EncodingKey::from_secret(secret)?,
            decoding: DecodingKey::from_secret(secret)?,
            validation,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Claims {
    sub: Uuid,
    login_generation: i64,
}

pub(super) struct AccountId(pub Uuid);

fn credentials(email: &str, password: &str) -> Result<String, ProxyError> {
    let email = email.trim().to_ascii_lowercase();
    let valid_address = email.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    });
    if email.len() > 254
        || !email.is_ascii()
        || email
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        || !valid_address
    {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Invalid email address",
        ));
    }
    if !(8..=1024).contains(&password.len()) {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Password must contain 8 to 1024 bytes",
        ));
    }
    Ok(email)
}

pub(super) async fn management_headers(request: Request, next: Next) -> Response {
    if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) && request
        .headers()
        .get("X-LLMProxy-Management")
        .is_none_or(|value| value != "1")
    {
        return ProxyError::new(
            ErrorKind::InvalidRequest,
            "Management mutation header is required",
        )
        .into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl FromRequestParts<ManagementState> for AccountId {
    type Rejection = ProxyError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ManagementState,
    ) -> Result<Self, ProxyError> {
        let invalid = || ProxyError::new(ErrorKind::Unauthorized, "Invalid management login");
        let mut token = None;
        for value in parts.headers.get_all(header::COOKIE) {
            let value = value.to_str().map_err(|_| invalid())?;
            for item in value.split(';') {
                let Some(value) = item.trim().strip_prefix("llmproxy_session=") else {
                    continue;
                };
                if token.replace(value).is_some() {
                    return Err(invalid());
                }
            }
        }
        let token = token
            .ok_or_else(|| ProxyError::new(ErrorKind::Unauthorized, "Management login required"))?;
        let jwt = &state.jwt;
        let claims = decode::<Claims>(token, &jwt.decoding, &jwt.validation)
            .map_err(|_| invalid())?
            .claims;
        state
            .store
            .check_management_login(claims.sub, claims.login_generation)
            .await?;
        Ok(Self(claims.sub))
    }
}

pub(super) async fn signup(
    State(state): State<ManagementState>,
    body: Result<Json<SignupRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ManagedAccount>), ProxyError> {
    let body = read_json(body)?;
    let email = credentials(&body.email, &body.password)?;
    let label = body.label.trim();
    if label.is_empty() || label.len() > 256 {
        return Err(ProxyError::new(
            ErrorKind::InvalidRequest,
            "Label must contain 1 to 256 bytes",
        ));
    }
    if body.signup_code.len() != 64
        || !body
            .signup_code
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ProxyError::new(
            ErrorKind::Unauthorized,
            "Invalid signup code",
        ));
    }
    let permit = state
        .password_jobs
        .clone()
        .try_acquire_owned()
        .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Password authentication is busy"))?;
    let password = body.password;
    let hash = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
            .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Cannot hash password"))
    })
    .await
    .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Password worker failed"))??;
    let account = state
        .store
        .create_account(
            &email,
            &hash,
            label,
            &Sha256::digest(body.signup_code.as_bytes()),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(account)))
}

pub(super) async fn login(
    State(state): State<ManagementState>,
    body: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<Response, ProxyError> {
    let body = read_json(body)?;
    let email = credentials(&body.email, &body.password)?;
    let account = state.store.password_account(&email).await?;
    let permit = state
        .password_jobs
        .clone()
        .try_acquire_owned()
        .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Password authentication is busy"))?;
    let password = body.password;
    let verified = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let argon2 = Argon2::default();
        let Some(account) = account else {
            // Missing accounts still perform the same bounded password work.
            argon2
                .hash_password(password.as_bytes())
                .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Cannot verify password"))?;
            return Ok::<_, ProxyError>(None);
        };
        let hash = PasswordHash::new(&account.password_hash)
            .map_err(|_| ProxyError::new(ErrorKind::Persistence, "Invalid stored password hash"))?;
        Ok(argon2
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
            .then_some(account))
    })
    .await
    .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Password worker failed"))??
    .ok_or_else(|| ProxyError::new(ErrorKind::Unauthorized, "Invalid email or password"))?;
    let claims = Claims {
        sub: verified.account.id,
        login_generation: verified.login_generation,
    };
    let token = encode(&Header::new(Algorithm::HS256), &claims, &state.jwt.encoding)
        .map_err(|_| ProxyError::new(ErrorKind::Unavailable, "Cannot sign management token"))?;
    let cookie = format!(
        "llmproxy_session={token}; Path=/management; HttpOnly; SameSite=Strict; Max-Age=34560000{}",
        if state.cookie_secure { "; Secure" } else { "" }
    );
    Ok((
        [(header::SET_COOKIE, cookie)],
        Json(LoginResponse {
            account: verified.account,
        }),
    )
        .into_response())
}

pub(super) async fn logout(
    State(state): State<ManagementState>,
    AccountId(account_id): AccountId,
) -> Result<Response, ProxyError> {
    state.store.revoke_management_logins(account_id).await?;
    let cookie = format!(
        "llmproxy_session=; Path=/management; HttpOnly; SameSite=Strict; Max-Age=0{}",
        if state.cookie_secure { "; Secure" } else { "" }
    );
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}
