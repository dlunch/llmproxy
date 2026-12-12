use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::json;
use uuid::Uuid;

pub const JWT_SECRET: &[u8] = b"management JWT fixture secret for tests";

pub fn management_token(account_id: Uuid, secret: &[u8]) -> String {
    encode(
        &Header::new(Algorithm::HS256),
        &json!({"sub":account_id,"login_generation":0}),
        &EncodingKey::from_secret(secret).unwrap(),
    )
    .unwrap()
}
