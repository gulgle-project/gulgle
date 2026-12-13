//! One-time import of the MongoDB data, run at startup when `MONGO_IMPORT_URL`
//! is set. Remove this module, `MONGO_IMPORT_URL` and the `mongodb` and `bson`
//! crates once the move to Postgres is final.

use std::collections::HashMap;

use anyhow::{Context, bail};
use bson::oid::ObjectId;
use bson::{Bson, DateTime, Document, doc};
use chrono::{SubsecRound, Utc};
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sqlx::types::Json;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::models::{BuiltInBang, CustomBang};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MongoUser {
    #[serde(rename = "_id")]
    id: ObjectId,
    provider: String,
    /// A string, or a number for users created before ids were stored as strings.
    external_id: Bson,
    display_name: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MongoSettings {
    #[serde(rename = "_id")]
    id: ObjectId,
    user_id: String,
    #[serde(default)]
    custom_bangs: Vec<CustomBang>,
    #[serde(default)]
    default_bang: Option<BuiltInBang>,
    last_modified: DateTime,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MongoFamily {
    family_id: String,
    user_id: String,
    expires_at: DateTime,
    created_at: DateTime,
    current: MongoCurrentToken,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MongoCurrentToken {
    selector: String,
    token_hash: String,
    created_at: DateTime,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MongoToken {
    selector: String,
    token_hash: String,
    family_id: String,
    expires_at: DateTime,
    created_at: DateTime,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportCounts {
    pub users: i32,
    pub settings: i32,
    pub families: i32,
    pub tokens: i32,
}

/// Imports everything in one transaction, or nothing. Does nothing when an
/// import has already completed, and refuses to import into tables that
/// already hold data.
pub async fn import_from_mongo(pool: &PgPool, mongo_url: &str) -> anyhow::Result<Option<ImportCounts>> {
    let mut tx = pool.begin().await?;
    // Serialises concurrent starts; the second one sees the first's result.
    sqlx::query!("LOCK TABLE mongo_import IN EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if sqlx::query_scalar!("SELECT EXISTS (SELECT 1 FROM mongo_import) AS \"done!\"")
        .fetch_one(&mut *tx)
        .await?
    {
        tracing::info!("MongoDB import already done; MONGO_IMPORT_URL can be removed");
        return Ok(None);
    }
    if sqlx::query_scalar!("SELECT EXISTS (SELECT 1 FROM users) AS \"any!\"")
        .fetch_one(&mut *tx)
        .await?
    {
        bail!("not importing from MongoDB: the users table already has rows");
    }

    let client = mongodb::Client::with_uri_str(mongo_url).await?;
    // Like the server did, fall back to "test" when the URL names no database.
    let mongo = client.default_database().unwrap_or_else(|| client.database("test"));
    tracing::info!("Importing MongoDB database {}...", mongo.name());

    let counts = copy(&mut tx, &mongo).await?;
    sqlx::query!(
        "INSERT INTO mongo_import (completed_at, users, settings, families, tokens) VALUES ($1, $2, $3, $4, $5)",
        Utc::now(),
        counts.users,
        counts.settings,
        counts.families,
        counts.tokens,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(
        "Imported from MongoDB: {} users, {} settings, {} sessions, {} refresh tokens",
        counts.users,
        counts.settings,
        counts.families,
        counts.tokens
    );
    Ok(Some(counts))
}

async fn copy(tx: &mut Transaction<'_, Postgres>, mongo: &mongodb::Database) -> anyhow::Result<ImportCounts> {
    let mut counts = ImportCounts::default();
    let now = DateTime::now();

    // Users, keeping their ObjectId to map the other collections.
    let mut user_ids: HashMap<String, Uuid> = HashMap::new();
    for user in read::<MongoUser>(mongo, "user", doc! {}).await? {
        let external_id = match &user.external_id {
            Bson::String(id) => id.clone(),
            Bson::Int32(id) => id.to_string(),
            Bson::Int64(id) => id.to_string(),
            Bson::Double(id) if id.fract() == 0.0 => format!("{id:.0}"),
            other => bail!("user {} has an unsupported externalId {other:?}", user.id),
        };
        let legacy_id = user.id.to_hex();
        let id = sqlx::query_scalar!(
            "INSERT INTO users (provider, external_id, display_name, email, legacy_object_id)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
            user.provider,
            external_id,
            user.display_name.filter(|name| !name.is_empty()),
            user.email.filter(|email| !email.is_empty()),
            legacy_id,
        )
        .fetch_one(&mut **tx)
        .await
        .with_context(|| format!("importing user {legacy_id} ({} {external_id})", user.provider))?;
        user_ids.insert(legacy_id, id);
        counts.users += 1;
    }

    for settings in read::<MongoSettings>(mongo, "settings", doc! {}).await? {
        let Some(&user_id) = user_ids.get(&settings.user_id) else {
            tracing::warn!("Skipping settings {} of unknown user {}", settings.id, settings.user_id);
            continue;
        };
        sqlx::query!(
            "INSERT INTO settings (user_id, custom_bangs, default_bang, last_modified) VALUES ($1, $2, $3, $4)",
            user_id,
            Json(&settings.custom_bangs) as _,
            settings.default_bang.as_ref().map(Json) as _,
            settings.last_modified.to_chrono().trunc_subsecs(3),
        )
        .execute(&mut **tx)
        .await
        .with_context(|| format!("importing settings {}", settings.id))?;
        counts.settings += 1;
    }

    // Only sessions that can still be used: refreshing must keep working.
    let mut family_ids: HashMap<String, Uuid> = HashMap::new();
    let usable = doc! { "revokedAt": { "$exists": false }, "expiresAt": { "$gt": now } };
    for family in read::<MongoFamily>(mongo, "refreshTokenFamily", usable).await? {
        let Some(&user_id) = user_ids.get(&family.user_id) else {
            tracing::warn!(
                "Skipping session {} of unknown user {}",
                family.family_id,
                family.user_id
            );
            continue;
        };
        let id = Uuid::parse_str(&family.family_id)
            .with_context(|| format!("session id {} is not a UUID", family.family_id))?;
        sqlx::query!(
            "INSERT INTO refresh_token_families
                 (id, user_id, current_selector, current_token_hash, current_created_at, expires_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            id,
            user_id,
            family.current.selector,
            family.current.token_hash,
            family.current.created_at.to_chrono(),
            family.expires_at.to_chrono(),
            family.created_at.to_chrono(),
        )
        .execute(&mut **tx)
        .await
        .with_context(|| format!("importing session {id}"))?;
        family_ids.insert(family.family_id, id);
        counts.families += 1;
    }

    // Every token of an imported session, so replaying an old one still
    // revokes its session.
    let imported: Vec<&String> = family_ids.keys().collect();
    let filter = doc! { "familyId": { "$in": imported } };
    for token in read::<MongoToken>(mongo, "refreshToken", filter).await? {
        let family_id = family_ids[&token.family_id];
        sqlx::query!(
            "INSERT INTO refresh_tokens (selector, token_hash, family_id, expires_at, created_at)
             VALUES ($1, $2, $3, $4, $5)",
            token.selector,
            token.token_hash,
            family_id,
            token.expires_at.to_chrono(),
            token.created_at.to_chrono(),
        )
        .execute(&mut **tx)
        .await
        .with_context(|| format!("importing refresh token {}", token.selector))?;
        counts.tokens += 1;
    }

    // Rotation and logout need the current token's record.
    let missing = sqlx::query_scalar!(
        "SELECT count(*) AS \"count!\" FROM refresh_token_families f
         WHERE NOT EXISTS (SELECT 1 FROM refresh_tokens t WHERE t.selector = f.current_selector)"
    )
    .fetch_one(&mut **tx)
    .await?;
    if missing > 0 {
        bail!("{missing} imported sessions have no record of their current refresh token");
    }
    Ok(counts)
}

async fn read<T: DeserializeOwned>(
    mongo: &mongodb::Database,
    collection: &str,
    filter: Document,
) -> anyhow::Result<Vec<T>> {
    let documents: Vec<Document> = mongo.collection(collection).find(filter).await?.try_collect().await?;
    documents
        .into_iter()
        .map(|document| {
            let id = document.get("_id").cloned();
            bson::from_document(document).with_context(|| format!("reading {collection} document {id:?}"))
        })
        .collect()
}
