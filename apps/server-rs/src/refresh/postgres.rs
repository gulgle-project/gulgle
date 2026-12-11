use chrono::{DateTime, Utc};
use sqlx::PgPool;

use super::{
    RefreshRotation, RefreshSessionStore, RefreshTokenFamily, RefreshTokenRecord, RefreshTokenReplacement, TokenRef,
};

/// Rotation is a conditional update of the family's current token, so of two
/// concurrent rotations of the same token only one can succeed.
#[derive(Clone)]
pub struct PgRefreshSessionStore {
    pool: PgPool,
}

impl PgRefreshSessionStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn revoke_family_of(&self, token: TokenRef<'_>, now: DateTime<Utc>) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE refresh_token_families SET revoked_at = $3
             WHERE revoked_at IS NULL
               AND id = (SELECT family_id FROM refresh_tokens WHERE selector = $1 AND token_hash = $2)",
            token.selector,
            token.token_hash,
            now,
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

impl RefreshSessionStore for PgRefreshSessionStore {
    async fn create(&self, family: &RefreshTokenFamily, token: &RefreshTokenRecord) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query!(
            "INSERT INTO refresh_token_families
                 (id, user_id, current_selector, current_token_hash, current_created_at, expires_at, created_at, revoked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            family.family_id,
            family.user_id,
            family.current.selector,
            family.current.token_hash,
            family.current.created_at,
            family.expires_at,
            family.created_at,
            family.revoked_at,
        )
        .execute(&mut *tx)
        .await?;
        insert_token(&mut tx, token).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn rotate(
        &self,
        current: TokenRef<'_>,
        replacement: &RefreshTokenReplacement,
        now: DateTime<Utc>,
    ) -> anyhow::Result<RefreshRotation> {
        let mut tx = self.pool.begin().await?;
        let family = sqlx::query!(
            "UPDATE refresh_token_families
             SET current_selector = $3, current_token_hash = $4, current_created_at = $5
             WHERE current_selector = $1 AND current_token_hash = $2
               AND revoked_at IS NULL AND expires_at > $6
             RETURNING id, user_id, expires_at",
            current.selector,
            current.token_hash,
            replacement.selector,
            replacement.token_hash,
            replacement.created_at,
            now,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(family) = family {
            insert_token(
                &mut tx,
                &RefreshTokenRecord {
                    selector: replacement.selector.clone(),
                    token_hash: replacement.token_hash.clone(),
                    family_id: family.id,
                    expires_at: family.expires_at,
                    created_at: replacement.created_at,
                },
            )
            .await?;
            tx.commit().await?;
            return Ok(RefreshRotation::Rotated {
                user_id: family.user_id,
            });
        }
        tx.rollback().await?;

        // A failed update for a known token is replay. Revoking the family also
        // ends a successor that a concurrent rotation created in the meantime.
        self.revoke_family_of(current, now).await?;
        Ok(RefreshRotation::Rejected)
    }

    async fn revoke(&self, token: TokenRef<'_>, now: DateTime<Utc>) -> anyhow::Result<()> {
        Ok(self.revoke_family_of(token, now).await?)
    }
}

async fn insert_token(tx: &mut sqlx::PgConnection, token: &RefreshTokenRecord) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO refresh_tokens (selector, token_hash, family_id, expires_at, created_at)
         VALUES ($1, $2, $3, $4, $5)",
        token.selector,
        token.token_hash,
        token.family_id,
        token.expires_at,
        token.created_at,
    )
    .execute(tx)
    .await?;
    Ok(())
}
