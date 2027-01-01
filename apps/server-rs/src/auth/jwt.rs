use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

use crate::refresh::ACCESS_TOKEN_TTL;

/// The web client reads `exp` from the payload to refresh ahead of expiry.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Claims {
    user_id: String,
    iat: u64,
    exp: u64,
}

pub fn create_token(key: &[u8], user_id: &str) -> anyhow::Result<String> {
    let iat = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let claims = Claims {
        user_id: user_id.to_string(),
        iat,
        exp: iat + ACCESS_TOKEN_TTL.as_secs(),
    };
    Ok(jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(key)?,
    )?)
}

/// Returns the user id of a valid, unexpired token.
pub fn verify_token(key: &[u8], token: &str) -> Option<String> {
    let mut validation = Validation::new(Algorithm::HS256);
    // No clock skew allowance: access tokens are short-lived anyway.
    validation.leeway = 0;
    let key = DecodingKey::from_secret(key).ok()?;
    jsonwebtoken::decode::<Claims>(token, &key, &validation)
        .ok()
        .map(|data| data.claims.user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn round_trips_the_user_id() {
        let token = create_token(KEY, "user-123").unwrap();
        assert_eq!(verify_token(KEY, &token).as_deref(), Some("user-123"));
    }

    #[test]
    fn rejects_a_token_signed_with_another_key() {
        let token = create_token(b"another key, also 32 bytes long!", "user-123").unwrap();
        assert_eq!(verify_token(KEY, &token), None);
    }

    #[test]
    fn rejects_an_expired_access_token() {
        let claims = Claims {
            user_id: "user-123".into(),
            iat: 1,
            exp: 2,
        };
        let token = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(KEY).unwrap(),
        )
        .unwrap();
        assert_eq!(verify_token(KEY, &token), None);
    }
}
