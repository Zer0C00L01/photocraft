use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

const JWT_ISSUER: &str = "photocraft-art-server";

/// Claims embedded in a customer-scoped session JWT.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionClaims {
    /// Subject: customer session ID from Jam 4 Apparel.
    pub sub: String,
    /// Bound Art Server editing session ID.
    pub sid: String,
    /// Issuer.
    pub iss: String,
    /// Issued-at Unix timestamp (seconds).
    pub iat: i64,
    /// Expiration Unix timestamp (seconds).
    pub exp: i64,
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("missing credentials")]
    Missing,
    #[error("invalid credentials")]
    Invalid,
    #[error("token expired")]
    Expired,
    #[error("token is not bound to this session")]
    WrongSession,
}

/// Constant-time byte slice comparison to prevent timing leaks on bearer secrets.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Extract the token from an `Authorization: Bearer <token>` header value.
pub fn extract_bearer(header_val: Option<&str>) -> Option<&str> {
    let raw = header_val?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() { Some(token.trim()) } else { None }
}

/// Verify server-to-server `ART_SERVER_API_SECRET` bearer token.
pub fn verify_api_secret(header_val: Option<&str>, expected_secret: &str) -> Result<(), AuthError> {
    let token = extract_bearer(header_val).ok_or(AuthError::Missing)?;
    if constant_time_eq(token.as_bytes(), expected_secret.as_bytes()) { Ok(()) } else { Err(AuthError::Invalid) }
}

/// Mint an HS256 JWT bound to `session_id` and `customer_session_id`.
pub fn mint_session_token(jwt_secret: &str, session_id: &str, customer_session_id: &str, expires_at: DateTime<Utc>) -> Result<String, AuthError> {
    let header_json = r#"{"alg":"HS256","typ":"JWT"}"#;
    let claims = SessionClaims {
        sub: customer_session_id.to_string(),
        sid: session_id.to_string(),
        iss: JWT_ISSUER.to_string(),
        iat: Utc::now().timestamp(),
        exp: expires_at.timestamp(),
    };
    let claims_json = serde_json::to_vec(&claims).map_err(|_| AuthError::Invalid)?;
    let header_b64 = URL_SAFE_NO_PAD.encode(header_json.as_bytes());
    let payload_b64 = URL_SAFE_NO_PAD.encode(&claims_json);
    let signing_input = format!("{header_b64}.{payload_b64}");

    let mut mac = HmacSha256::new_from_slice(jwt_secret.as_bytes()).map_err(|_| AuthError::Invalid)?;
    mac.update(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());

    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Verify an HS256 session JWT and assert it is valid, unexpired, and bound to `expected_session_id`.
pub fn verify_session_token(token: &str, jwt_secret: &str, expected_session_id: &str) -> Result<SessionClaims, AuthError> {
    let mut parts = token.split('.');
    let header_b64 = parts.next().ok_or(AuthError::Invalid)?;
    let payload_b64 = parts.next().ok_or(AuthError::Invalid)?;
    let sig_b64 = parts.next().ok_or(AuthError::Invalid)?;
    if parts.next().is_some() {
        return Err(AuthError::Invalid);
    }

    let header_bytes = URL_SAFE_NO_PAD.decode(header_b64).map_err(|_| AuthError::Invalid)?;
    let header: serde_json::Value = serde_json::from_slice(&header_bytes).map_err(|_| AuthError::Invalid)?;
    if header.get("alg").and_then(serde_json::Value::as_str) != Some("HS256") {
        return Err(AuthError::Invalid);
    }

    let signing_input = format!("{header_b64}.{payload_b64}");
    let mut mac = HmacSha256::new_from_slice(jwt_secret.as_bytes()).map_err(|_| AuthError::Invalid)?;
    mac.update(signing_input.as_bytes());
    let expected_sig = mac.finalize().into_bytes();
    let provided_sig = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| AuthError::Invalid)?;
    if !constant_time_eq(&expected_sig, &provided_sig) {
        return Err(AuthError::Invalid);
    }

    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|_| AuthError::Invalid)?;
    let claims: SessionClaims = serde_json::from_slice(&payload_bytes).map_err(|_| AuthError::Invalid)?;

    if claims.iss != JWT_ISSUER {
        return Err(AuthError::Invalid);
    }
    if claims.exp <= Utc::now().timestamp() {
        return Err(AuthError::Expired);
    }
    if claims.sid != expected_session_id {
        return Err(AuthError::WrongSession);
    }

    Ok(claims)
}
