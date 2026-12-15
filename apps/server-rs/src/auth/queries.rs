use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::models::Platform;

/// A login started at the OAuth provider and waiting for its callback.
pub struct PendingLogin {
    pub provider: String,
    pub code_verifier: String,
    pub platform: Platform,
}

pub async fn insert(
    db: &PgPool,
    auth_code: &str,
    provider: &str,
    code_verifier: &str,
    platform: Platform,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO oauth_logins (auth_code, provider, code_verifier, platform) VALUES ($1, $2, $3, $4)",
        auth_code,
        provider,
        code_verifier,
        platform.as_str(),
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Deletes and returns the login if it started at or after `not_before`, so
/// every login can be finished once.
pub async fn take(db: &PgPool, auth_code: &str, not_before: DateTime<Utc>) -> sqlx::Result<Option<PendingLogin>> {
    let row = sqlx::query!(
        "DELETE FROM oauth_logins WHERE auth_code = $1 AND created_at >= $2
         RETURNING provider, code_verifier, platform",
        auth_code,
        not_before,
    )
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| PendingLogin {
        provider: row.provider,
        code_verifier: row.code_verifier,
        platform: Platform::from_db(&row.platform),
    }))
}

pub async fn delete_started_before(db: &PgPool, cutoff: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query!("DELETE FROM oauth_logins WHERE created_at < $1", cutoff)
        .execute(db)
        .await?;
    Ok(())
}
