use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use bson::oid::ObjectId;
use bson::{DateTime, doc};
use mongodb::error::{ErrorKind, WriteFailure};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::models::{BuiltInBang, CustomBang, Settings};
use crate::state::SharedState;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDto {
    #[serde(default)]
    custom_bangs: Vec<CustomBang>,
    #[serde(default)]
    default_bang: Option<BuiltInBang>,
    #[serde(serialize_with = "serialize_js_date", deserialize_with = "deserialize_js_date")]
    last_modified: DateTime,
}

impl From<Settings> for SettingsDto {
    fn from(settings: Settings) -> Self {
        Self {
            custom_bangs: settings.custom_bangs,
            default_bang: settings.default_bang,
            last_modified: settings.last_modified,
        }
    }
}

pub async fn pull(State(state): State<SharedState>, AuthUser(user_id): AuthUser) -> AppResult<Json<SettingsDto>> {
    require_existing_user(&state, &user_id).await?;

    let settings = state.settings();
    if let Some(stored) = settings.find_one(doc! { "userId": &user_id }).await? {
        return Ok(Json(stored.into()));
    }

    // If no settings exist, create default settings
    let defaults = Settings {
        id: None,
        user_id: user_id.clone(),
        custom_bangs: Vec::new(),
        default_bang: None,
        last_modified: DateTime::now(),
    };
    match settings.insert_one(&defaults).await {
        Ok(_) => Ok(Json(defaults.into())),
        // A concurrent pull created them first.
        Err(error) if is_duplicate_key(&error) => settings
            .find_one(doc! { "userId": &user_id })
            .await?
            .map(|stored| Json(stored.into()))
            .ok_or(AppError::NotFound),
        Err(error) => Err(error.into()),
    }
}

pub async fn push(
    State(state): State<SharedState>,
    AuthUser(user_id): AuthUser,
    body: Bytes,
) -> AppResult<Json<SettingsDto>> {
    let input: SettingsDto = serde_json::from_slice(&body).map_err(|_| AppError::BadRequest("Invalid settings"))?;
    require_existing_user(&state, &user_id).await?;

    let settings = state.settings();
    // One conditional write, so two concurrent pushes cannot both pass the
    // conflict check: a stored version newer than the pushed one wins.
    let update_if_not_newer = async || {
        settings
            .find_one_and_update(
                doc! { "userId": &user_id, "lastModified": { "$lte": input.last_modified } },
                doc! { "$set": {
                    "customBangs": bson::to_bson(&input.custom_bangs).map_err(anyhow::Error::from)?,
                    "defaultBang": bson::to_bson(&input.default_bang).map_err(anyhow::Error::from)?,
                    "lastModified": input.last_modified,
                } },
            )
            .await
            .map(|updated| updated.is_some())
            .map_err(AppError::from)
    };

    if update_if_not_newer().await? {
        return Ok(Json(input));
    }
    let created = Settings {
        id: None,
        user_id: user_id.clone(),
        custom_bangs: input.custom_bangs.clone(),
        default_bang: input.default_bang.clone(),
        last_modified: input.last_modified,
    };
    match settings.insert_one(&created).await {
        Ok(_) => Ok(Json(input)),
        // The settings exist. The update missed either because they are newer,
        // or because a concurrent push created them after it ran.
        Err(error) if is_duplicate_key(&error) => match update_if_not_newer().await? {
            true => Ok(Json(input)),
            false => Err(AppError::Conflict),
        },
        Err(error) => Err(error.into()),
    }
}

/// An access token outlives account deletion by up to its TTL.
async fn require_existing_user(state: &SharedState, user_id: &str) -> AppResult<()> {
    let Ok(id) = ObjectId::parse_str(user_id) else {
        return Err(AppError::Unauthorized);
    };
    match state.users().find_one(doc! { "_id": id }).await? {
        Some(_) => Ok(()),
        None => Err(AppError::Unauthorized),
    }
}

fn is_duplicate_key(error: &mongodb::error::Error) -> bool {
    matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000)
}

/// Accepts what JavaScript's `new Date()` was given in practice: RFC 3339
/// strings with or without fractional seconds (web, iOS) or epoch milliseconds.
fn deserialize_js_date<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DateTime, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Text(String),
        Millis(i64),
    }

    match Input::deserialize(deserializer)? {
        Input::Text(text) => chrono::DateTime::parse_from_rfc3339(&text)
            .map(|date| DateTime::from_chrono(date.to_utc()))
            .map_err(serde::de::Error::custom),
        // chrono's range lies within JavaScript's, so both can represent it.
        Input::Millis(millis) => chrono::DateTime::from_timestamp_millis(millis)
            .map(DateTime::from_chrono)
            .ok_or_else(|| serde::de::Error::custom("timestamp out of range")),
    }
}

/// Formats like JavaScript's `Date.prototype.toISOString`, always with milliseconds.
fn serialize_js_date<S: Serializer>(date: &DateTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&date.to_chrono().format("%Y-%m-%dT%H:%M:%S%.3fZ"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(last_modified: serde_json::Value) -> Result<SettingsDto, serde_json::Error> {
        serde_json::from_value(serde_json::json!({ "lastModified": last_modified }))
    }

    #[test]
    fn accepts_dates_from_the_web_and_ios_clients() {
        let web = parse("2026-12-09T10:00:00.123Z".into()).unwrap();
        assert_eq!(web.last_modified.timestamp_millis() % 1000, 123);
        let ios = parse("2026-12-09T10:00:00Z".into()).unwrap();
        assert_eq!(ios.last_modified.timestamp_millis() % 1000, 0);
        assert!(parse("yesterday".into()).is_err());
        assert_eq!(
            parse(1_765_274_400_000_i64.into())
                .unwrap()
                .last_modified
                .timestamp_millis(),
            1_765_274_400_000
        );
        assert!(parse(i64::MAX.into()).is_err());
    }

    #[test]
    fn writes_dates_like_to_iso_string() {
        let dto = parse("2026-12-09T11:00:00+01:00".into()).unwrap();
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["lastModified"], "2026-12-09T10:00:00.000Z");
        assert_eq!(json["customBangs"], serde_json::json!([]));
        assert_eq!(json["defaultBang"], serde_json::Value::Null);
    }

    #[test]
    fn requires_custom_bangs_to_be_marked_custom() {
        let bang = serde_json::json!({ "t": "x", "s": "X", "u": "https://x/{{{s}}}", "d": "x" });
        let mut custom = bang.clone();
        custom["c"] = true.into();
        let with = |bangs| {
            serde_json::from_value::<SettingsDto>(serde_json::json!({
                "customBangs": bangs, "lastModified": "2026-12-09T10:00:00Z"
            }))
        };
        assert!(with(serde_json::json!([custom])).is_ok());
        assert!(with(serde_json::json!([bang])).is_err());
    }
}
