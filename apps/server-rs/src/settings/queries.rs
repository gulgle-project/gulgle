use chrono::{DateTime, Utc};
use sqlx::PgPool;
use sqlx::types::Json;
use uuid::Uuid;

use crate::models::{BuiltInBang, CustomBang};

pub struct Settings {
    pub custom_bangs: Vec<CustomBang>,
    pub default_bang: Option<BuiltInBang>,
    pub last_modified: DateTime<Utc>,
}

pub async fn find(db: &PgPool, user_id: Uuid) -> sqlx::Result<Option<Settings>> {
    // jsonb columns decode to `serde_json::Value` unless the alias names a type.
    let row = sqlx::query!(
        r#"SELECT custom_bangs AS "custom_bangs: Json<Vec<CustomBang>>",
                  default_bang AS "default_bang: Json<BuiltInBang>",
                  last_modified
           FROM settings WHERE user_id = $1"#,
        user_id,
    )
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| Settings {
        custom_bangs: row.custom_bangs.0,
        default_bang: row.default_bang.map(|bang| bang.0),
        last_modified: row.last_modified,
    }))
}

/// Stores default settings unless the user already has some.
pub async fn insert_default(db: &PgPool, user_id: Uuid, last_modified: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO settings (user_id, last_modified) VALUES ($1, $2) ON CONFLICT (user_id) DO NOTHING",
        user_id,
        last_modified,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Stores the settings unless the stored ones are newer, and returns whether
/// it did. One statement, so two concurrent saves cannot both pass the check.
pub async fn save_unless_newer(db: &PgPool, user_id: Uuid, settings: &Settings) -> sqlx::Result<bool> {
    let written = sqlx::query_scalar!(
        "INSERT INTO settings (user_id, custom_bangs, default_bang, last_modified) VALUES ($1, $2, $3, $4)
         ON CONFLICT (user_id) DO UPDATE
             SET custom_bangs = excluded.custom_bangs,
                 default_bang = excluded.default_bang,
                 last_modified = excluded.last_modified
             WHERE settings.last_modified <= excluded.last_modified
         RETURNING user_id",
        user_id,
        Json(&settings.custom_bangs) as _,
        settings.default_bang.as_ref().map(Json) as _,
        settings.last_modified,
    )
    .fetch_optional(db)
    .await?;
    Ok(written.is_some())
}
