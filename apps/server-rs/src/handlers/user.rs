use anyhow::{Context, anyhow};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bson::oid::ObjectId;
use bson::{Document, doc};
use futures_util::TryStreamExt;
use mongodb::options::FindOptions;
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
    let id = ObjectId::parse_str(&user_id).context("access token carries an invalid user id")?;
    let user = state
        .users()
        .find_one(doc! { "_id": id })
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

pub async fn delete_current(State(state): State<SharedState>, AuthUser(user_id): AuthUser) -> AppResult<StatusCode> {
    let id = ObjectId::parse_str(&user_id).map_err(|_| AppError::BadRequest(""))?;
    delete_user_data(&state, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Succeeds when the data is already gone, so retries are safe.
async fn delete_user_data(state: &SharedState, id: ObjectId) -> AppResult<()> {
    let user_id = id.to_hex();
    let families = state.db.collection::<Document>("refreshTokenFamily");
    let family_ids: Vec<String> = families
        .find(doc! { "userId": &user_id })
        .with_options(
            FindOptions::builder()
                .projection(doc! { "_id": 0, "familyId": 1 })
                .build(),
        )
        .await?
        .try_collect::<Vec<_>>()
        .await?
        .into_iter()
        .filter_map(|family| family.get_str("familyId").ok().map(str::to_string))
        .collect();

    // Delete the identity first so an access token used concurrently cannot
    // recreate user-owned data while the remaining records are being removed.
    state.users().delete_one(doc! { "_id": id }).await?;
    families.delete_many(doc! { "userId": &user_id }).await?;
    if !family_ids.is_empty() {
        state
            .db
            .collection::<Document>("refreshToken")
            .delete_many(doc! { "familyId": { "$in": family_ids } })
            .await?;
    }
    state.settings().delete_many(doc! { "userId": &user_id }).await?;
    Ok(())
}
