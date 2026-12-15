pub mod queries;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use self::queries::Settings;
use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::models::{Bang, CustomBang};
use crate::state::SharedState;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDto {
    #[serde(default)]
    custom_bangs: Vec<CustomBang>,
    #[serde(default)]
    default_bang: Option<Bang>,
    #[serde(serialize_with = "serialize_js_date", deserialize_with = "deserialize_js_date")]
    last_modified: DateTime<Utc>,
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

impl From<SettingsDto> for Settings {
    fn from(dto: SettingsDto) -> Self {
        Self {
            custom_bangs: dto.custom_bangs,
            default_bang: dto.default_bang,
            last_modified: dto.last_modified,
        }
    }
}

pub async fn pull(State(state): State<SharedState>, AuthUser(user_id): AuthUser) -> AppResult<Json<SettingsDto>> {
    if let Some(stored) = queries::find(&state.db, user_id).await? {
        return Ok(Json(stored.into()));
    }

    // If no settings exist, create default settings. A concurrent pull may
    // have created them first; then this inserts nothing and both return theirs.
    queries::insert_default(&state.db, user_id, now_millis())
        .await
        .map_err(unless_user_deleted)?;
    let stored = queries::find(&state.db, user_id).await?;
    stored.map(|stored| Json(stored.into())).ok_or(AppError::NotFound)
}

pub async fn push(
    State(state): State<SharedState>,
    AuthUser(user_id): AuthUser,
    body: Bytes,
) -> AppResult<Json<SettingsDto>> {
    let input: SettingsDto = serde_json::from_slice(&body).map_err(|_| AppError::BadRequest("Invalid settings"))?;
    let settings = Settings::from(input);
    // A stored version newer than the pushed one wins.
    let written = queries::save_unless_newer(&state.db, user_id, &settings)
        .await
        .map_err(unless_user_deleted)?;
    if written {
        Ok(Json(settings.into()))
    } else {
        Err(AppError::Conflict)
    }
}

/// An access token outlives account deletion by up to its TTL; writing for a
/// deleted user violates the foreign key.
fn unless_user_deleted(error: sqlx::Error) -> AppError {
    match error.as_database_error() {
        Some(database_error) if database_error.is_foreign_key_violation() => AppError::Unauthorized,
        _ => error.into(),
    }
}

/// JavaScript dates have millisecond precision; Postgres keeps microseconds.
fn now_millis() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(3)
}

/// Accepts RFC 3339 strings with fractional seconds (web) or without (iOS).
fn deserialize_js_date<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DateTime<Utc>, D::Error> {
    let text = String::deserialize(deserializer)?;
    let date = DateTime::parse_from_rfc3339(&text).map_err(serde::de::Error::custom)?;
    // Like `new Date()`, which drops anything below milliseconds.
    Ok(date.to_utc().trunc_subsecs(3))
}

/// Formats like JavaScript's `Date.prototype.toISOString`, always with milliseconds.
fn serialize_js_date<S: Serializer>(date: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&date.format("%Y-%m-%dT%H:%M:%S%.3fZ"))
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
        assert!(parse(1_765_274_400_000_i64.into()).is_err());
    }

    #[test]
    fn keeps_millisecond_precision_like_javascript() {
        let micros = parse("2026-12-09T10:00:00.123456Z".into()).unwrap();
        assert_eq!(micros.last_modified.timestamp_subsec_micros(), 123_000);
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

    #[test]
    fn keeps_a_custom_default_bang_custom() {
        let bang = serde_json::json!({ "t": "x", "s": "X", "u": "https://x/{{{s}}}", "d": "x" });
        let mut custom = bang.clone();
        custom["c"] = true.into();
        for default_bang in [bang, custom] {
            let dto: SettingsDto = serde_json::from_value(serde_json::json!({
                "defaultBang": default_bang, "lastModified": "2026-12-09T10:00:00Z"
            }))
            .unwrap();
            assert_eq!(serde_json::to_value(&dto).unwrap()["defaultBang"], default_bang);
        }
    }
}
