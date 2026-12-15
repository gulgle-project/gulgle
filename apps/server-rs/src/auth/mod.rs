pub mod cookies;
pub mod github;
pub mod jwt;
pub mod queries;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use uuid::Uuid;

use self::cookies::{CookieJar, REFRESH_COOKIE, get_cookie};
use crate::error::AppError;
use crate::state::SharedState;

/// The user id from a valid `Authorization: Bearer <jwt>` header. Tokens
/// with an id that is not a UUID were issued for MongoDB ids before the move
/// to Postgres; the client refreshes them.
pub struct AuthUser(pub Uuid);

impl FromRequestParts<SharedState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &SharedState) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(AppError::Unauthorized)?;
        jwt::verify_token(&state.config.jwt_key, token)
            .and_then(|user_id| Uuid::parse_str(&user_id).ok())
            .map(AuthUser)
            .ok_or(AppError::Unauthorized)
    }
}

pub async fn refresh(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let jar = CookieJar::new(state.config.dev_env, &headers);
    let unauthorized = || (StatusCode::UNAUTHORIZED, [(SET_COOKIE, jar.clear_refresh())]).into_response();

    let cookie_token = get_cookie(&headers, REFRESH_COOKIE);
    let token = match cookie_token {
        Some(token) => Some(token.to_string()),
        None => match refresh_token_from_body(&headers, &body) {
            Ok(token) => token,
            Err(error) => {
                tracing::error!("Refresh token error: {error}");
                return unauthorized();
            }
        },
    };

    let rotated = match state.refresh_tokens.rotate(token.as_deref()).await {
        Ok(Some(rotated)) => rotated,
        Ok(None) => {
            if token.is_some() {
                // A presented but rejected token means an expired session or a replayed
                // (possibly stolen) token that revoked its family. Worth surfacing.
                tracing::warn!("Refresh token rotation rejected");
            }
            return unauthorized();
        }
        Err(error) => {
            tracing::error!("Refresh token error: {error:#}");
            return unauthorized();
        }
    };

    let access_token = match jwt::create_token(&state.config.jwt_key, &rotated.user_id.to_string()) {
        Ok(token) => token,
        Err(error) => {
            tracing::error!("Refresh token error: {error:#}");
            return unauthorized();
        }
    };
    // Native clients present the token in the request body because they cannot
    // use the browser's HttpOnly cookie. Return the rotated successor to them.
    let body = if cookie_token.is_some() {
        json!({ "accessToken": access_token })
    } else {
        json!({ "accessToken": access_token, "refreshToken": rotated.token })
    };
    ([(SET_COOKIE, jar.refresh(&rotated.token))], Json(body)).into_response()
}

fn refresh_token_from_body(headers: &HeaderMap, body: &[u8]) -> serde_json::Result<Option<String>> {
    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"));
    if !is_json {
        return Ok(None);
    }
    let body: Value = serde_json::from_slice(body)?;
    // Must match the `refreshToken` key returned by the refresh endpoint's JSON body.
    Ok(body.get("refreshToken").and_then(Value::as_str).map(str::to_string))
}

pub async fn logout(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(error) = state.refresh_tokens.revoke(get_cookie(&headers, REFRESH_COOKIE)).await {
        // Local logout must still remove the browser credential if persistence is unavailable.
        tracing::error!("Logout error: {error:#}");
    }
    let jar = CookieJar::new(state.config.dev_env, &headers);
    (StatusCode::NO_CONTENT, [(SET_COOKIE, jar.clear_refresh())]).into_response()
}
