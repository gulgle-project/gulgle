use anyhow::anyhow;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;

use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserDto {
    display_name: String,
    email: Option<String>,
}

pub async fn get_current(State(state): State<SharedState>, AuthUser(user_id): AuthUser) -> AppResult<Json<UserDto>> {
    let user = sqlx::query!("SELECT display_name, email FROM users WHERE id = $1", user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    // The Node server's DTO schema required a display name too, and failed the
    // same way for GitHub accounts without one.
    let display_name = user
        .display_name
        .ok_or_else(|| anyhow!("user {user_id} has no display name"))?;
    Ok(Json(UserDto {
        display_name,
        email: user.email,
    }))
}

/// Settings and refresh sessions go with the user (`ON DELETE CASCADE`).
/// Succeeds when the user is already gone, so retries are safe.
pub async fn delete_current(State(state): State<SharedState>, AuthUser(user_id): AuthUser) -> AppResult<StatusCode> {
    sqlx::query!("DELETE FROM users WHERE id = $1", user_id)
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
