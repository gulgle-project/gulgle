use std::time::Duration;

use bson::{DateTime, doc};
use mongodb::options::IndexOptions;
use mongodb::{Collection, Database, IndexModel};

use super::{
    RefreshRotation, RefreshSessionStore, RefreshTokenFamily, RefreshTokenRecord, RefreshTokenReplacement, TokenRef,
};

const TOKEN_COLLECTION: &str = "refreshToken";
// A "family" is one login session's chain of rotated refresh tokens;
// see the RefreshTokenFamily doc comment.
const FAMILY_COLLECTION: &str = "refreshTokenFamily";

pub async fn ensure_refresh_session_indexes(db: &Database) -> mongodb::error::Result<()> {
    let unique = |keys| {
        IndexModel::builder()
            .keys(keys)
            .options(IndexOptions::builder().unique(true).build())
            .build()
    };
    let expires = || {
        IndexModel::builder()
            .keys(doc! { "expiresAt": 1 })
            .options(IndexOptions::builder().expire_after(Duration::ZERO).build())
            .build()
    };

    db.collection::<RefreshTokenRecord>(TOKEN_COLLECTION)
        .create_indexes([unique(doc! { "selector": 1 }), expires()])
        .await?;
    db.collection::<RefreshTokenFamily>(FAMILY_COLLECTION)
        .create_indexes([
            unique(doc! { "familyId": 1 }),
            unique(doc! { "current.selector": 1 }),
            expires(),
        ])
        .await?;
    Ok(())
}

/// A family is one Mongo document. Its `current` token is replaced with a
/// find-and-update compare-and-set, so rotation and family invalidation never
/// need a MongoDB transaction (and therefore work on standalone deployments).
#[derive(Clone)]
pub struct MongoRefreshSessionStore {
    tokens: Collection<RefreshTokenRecord>,
    families: Collection<RefreshTokenFamily>,
}

impl MongoRefreshSessionStore {
    pub fn new(db: &Database) -> Self {
        Self {
            tokens: db.collection(TOKEN_COLLECTION),
            families: db.collection(FAMILY_COLLECTION),
        }
    }

    async fn revoke_family_of(&self, token: TokenRef<'_>, now: DateTime) -> mongodb::error::Result<()> {
        let known = self
            .tokens
            .find_one(doc! { "selector": token.selector, "tokenHash": token.token_hash })
            .await?;
        if let Some(known) = known {
            self.families
                .update_one(
                    doc! { "familyId": known.family_id, "revokedAt": { "$exists": false } },
                    doc! { "$set": { "revokedAt": now } },
                )
                .await?;
        }
        Ok(())
    }
}

impl RefreshSessionStore for MongoRefreshSessionStore {
    async fn create(&self, family: &RefreshTokenFamily, token: &RefreshTokenRecord) -> anyhow::Result<()> {
        self.tokens.insert_one(token).await?;
        self.families.insert_one(family).await?;
        Ok(())
    }

    async fn rotate(
        &self,
        current: TokenRef<'_>,
        replacement: &RefreshTokenReplacement,
        now: DateTime,
    ) -> anyhow::Result<RefreshRotation> {
        let family = self
            .families
            .find_one_and_update(
                doc! {
                    "current.selector": current.selector,
                    "current.tokenHash": current.token_hash,
                    "revokedAt": { "$exists": false },
                    "expiresAt": { "$gt": now },
                },
                doc! { "$set": { "current": bson::to_bson(replacement)? } },
            )
            .await?;
        if let Some(family) = family {
            self.tokens
                .insert_one(RefreshTokenRecord {
                    selector: replacement.selector.clone(),
                    token_hash: replacement.token_hash.clone(),
                    family_id: family.family_id,
                    expires_at: family.expires_at,
                    created_at: replacement.created_at,
                })
                .await?;
            return Ok(RefreshRotation::Rotated {
                user_id: family.user_id,
            });
        }

        // A failed CAS for a known token is replay. This update is against the
        // family document, so it also revokes a successor created by another
        // process between the failed CAS and this lookup.
        self.revoke_family_of(current, now).await?;
        Ok(RefreshRotation::Rejected)
    }

    async fn revoke(&self, token: TokenRef<'_>, now: DateTime) -> anyhow::Result<()> {
        Ok(self.revoke_family_of(token, now).await?)
    }
}
