use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sqlx::types::Json as Jsonb;

use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::models::{BuiltInBang, CustomBang};
use crate::state::SharedState;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDto {
    #[serde(default)]
    custom_bangs: Vec<CustomBang>,
    // The Node server validated this with `z.union([BuiltIn, Custom])`, whose
    // first (non-strict) member matched and stripped `c`, so a stored default
    // bang never has it. Keep that: clients don't depend on it.
    #[serde(default)]
    default_bang: Option<BuiltInBang>,
    #[serde(serialize_with = "serialize_js_date", deserialize_with = "deserialize_js_date")]
    last_modified: DateTime<Utc>,
}

pub async fn pull(State(state): State<SharedState>, AuthUser(user_id): AuthUser) -> AppResult<Json<SettingsDto>> {
    let select = async || {
        sqlx::query!(
            r#"SELECT custom_bangs AS "custom_bangs: Jsonb<Vec<CustomBang>>",
                      default_bang AS "default_bang: Jsonb<BuiltInBang>",
                      last_modified
               FROM settings WHERE user_id = $1"#,
            user_id,
        )
        .fetch_optional(&state.db)
        .await
        .map(|row| {
            row.map(|row| SettingsDto {
                custom_bangs: row.custom_bangs.0,
                default_bang: row.default_bang.map(|bang| bang.0),
                last_modified: row.last_modified,
            })
        })
    };
    if let Some(stored) = select().await? {
        return Ok(Json(stored));
    }

    // If no settings exist, create default settings. A concurrent pull may
    // have created them first; then this inserts nothing and both return theirs.
    sqlx::query!(
        "INSERT INTO settings (user_id, last_modified) VALUES ($1, $2) ON CONFLICT (user_id) DO NOTHING",
        user_id,
        now_millis(),
    )
    .execute(&state.db)
    .await
    .map_err(unless_user_deleted)?;
    select().await?.map(Json).ok_or(AppError::NotFound)
}

pub async fn push(
    State(state): State<SharedState>,
    AuthUser(user_id): AuthUser,
    body: Bytes,
) -> AppResult<Json<SettingsDto>> {
    let input: SettingsDto = serde_json::from_slice(&body).map_err(|_| AppError::BadRequest("Invalid settings"))?;

    // One statement, so two concurrent pushes cannot both pass the conflict
    // check: a stored version newer than the pushed one wins.
    let written = sqlx::query_scalar!(
        "INSERT INTO settings (user_id, custom_bangs, default_bang, last_modified) VALUES ($1, $2, $3, $4)
         ON CONFLICT (user_id) DO UPDATE
             SET custom_bangs = excluded.custom_bangs,
                 default_bang = excluded.default_bang,
                 last_modified = excluded.last_modified
             WHERE settings.last_modified <= excluded.last_modified
         RETURNING user_id",
        user_id,
        Jsonb(&input.custom_bangs) as _,
        input.default_bang.as_ref().map(Jsonb) as _,
        input.last_modified,
    )
    .fetch_optional(&state.db)
    .await
    .map_err(unless_user_deleted)?;
    match written {
        Some(_) => Ok(Json(input)),
        None => Err(AppError::Conflict),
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

/// Accepts what JavaScript's `new Date()` was given in practice: RFC 3339
/// strings with or without fractional seconds (web, iOS) or epoch milliseconds.
fn deserialize_js_date<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DateTime<Utc>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Text(String),
        Millis(i64),
    }

    let date = match Input::deserialize(deserializer)? {
        Input::Text(text) => DateTime::parse_from_rfc3339(&text)
            .map(|date| date.to_utc())
            .map_err(serde::de::Error::custom)?,
        // chrono's range lies within JavaScript's, so both can represent it.
        Input::Millis(millis) => {
            DateTime::from_timestamp_millis(millis).ok_or_else(|| serde::de::Error::custom("timestamp out of range"))?
        }
    };
    // Like `new Date()`, which drops anything below milliseconds.
    Ok(date.trunc_subsecs(3))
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
        let millis = parse(1_765_274_400_000_i64.into()).unwrap();
        assert_eq!(millis.last_modified.timestamp_millis(), 1_765_274_400_000);
        assert!(parse(i64::MAX.into()).is_err());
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
}
