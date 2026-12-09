use std::sync::Arc;
use std::time::Duration;

use bson::doc;
use mongodb::options::IndexOptions;
use mongodb::{Client, Collection, Database, IndexModel};

use crate::config::Config;
use crate::models::{AuthEntity, Settings, User};
use crate::refresh::{MongoRefreshSessionStore, RefreshTokenService, ensure_refresh_session_indexes};

/// Abandoned OAuth logins are dropped after this long.
pub const AUTH_TTL: Duration = Duration::from_secs(10 * 60);

pub type SharedState = Arc<AppState>;

pub struct AppState {
    pub config: Config,
    pub db: Database,
    pub http: reqwest::Client,
    pub refresh_tokens: RefreshTokenService<MongoRefreshSessionStore>,
}

impl AppState {
    pub async fn connect(config: Config) -> anyhow::Result<SharedState> {
        let client = Client::with_uri_str(&config.mongo_url).await?;
        // The Node driver's `client.db()` falls back to "test" when the URL
        // names no database; keep using the same one.
        let db = client.default_database().unwrap_or_else(|| client.database("test"));
        Self::new(config, db)
    }

    pub fn new(config: Config, db: Database) -> anyhow::Result<SharedState> {
        let http = reqwest::Client::builder()
            // GitHub's API rejects requests without a User-Agent.
            .user_agent("gulgle-server")
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Arc::new(Self {
            refresh_tokens: RefreshTokenService::new(MongoRefreshSessionStore::new(&db)),
            config,
            db,
            http,
        }))
    }

    pub fn users(&self) -> Collection<User> {
        self.db.collection("user")
    }

    pub fn settings(&self) -> Collection<Settings> {
        self.db.collection("settings")
    }

    pub fn auth(&self) -> Collection<AuthEntity> {
        self.db.collection("auth")
    }

    /// Creates indexes and removes login records left by the Node server,
    /// which never deleted them. Idempotent; runs before the server listens.
    pub async fn prepare_database(&self) -> anyhow::Result<()> {
        ensure_refresh_session_indexes(&self.db).await?;
        self.auth()
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "createdAt": 1 })
                    .options(IndexOptions::builder().expire_after(AUTH_TTL).build())
                    .build(),
            )
            .await?;
        self.auth()
            .delete_many(doc! { "createdAt": { "$exists": false } })
            .await?;
        self.settings()
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "userId": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "creating the unique settings.userId index failed (duplicate settings for a user?): {error}"
                )
            })?;
        Ok(())
    }

    pub async fn ping(&self) -> mongodb::error::Result<()> {
        self.db.run_command(doc! { "ping": 1 }).await.map(|_| ())
    }
}
