use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use sqlx::PgPool;

use crate::config::Config;
use crate::db;
use crate::refresh::{PgRefreshSessionStore, RefreshTokenService};
use crate::{auth, refresh};

/// Abandoned OAuth logins are dropped after this long.
pub const AUTH_TTL: Duration = Duration::from_secs(10 * 60);

pub type SharedState = Arc<AppState>;

pub struct AppState {
    pub config: Config,
    pub db: PgPool,
    pub http: reqwest::Client,
    pub refresh_tokens: RefreshTokenService<PgRefreshSessionStore>,
}

impl AppState {
    /// Connects and brings the schema up to date.
    pub async fn connect(config: Config) -> anyhow::Result<SharedState> {
        let db = db::connect(&config.database_url).await?;
        Self::new(config, db)
    }

    pub fn new(config: Config, db: PgPool) -> anyhow::Result<SharedState> {
        let http = reqwest::Client::builder()
            // GitHub's API rejects requests without a User-Agent.
            .user_agent("gulgle-server")
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Arc::new(Self {
            refresh_tokens: RefreshTokenService::new(PgRefreshSessionStore::new(db.clone())),
            config,
            db,
            http,
        }))
    }

    /// Deletes logins and sessions that can no longer be used. Lookups already
    /// ignore them; this only keeps the tables small.
    pub async fn delete_expired(&self) -> sqlx::Result<()> {
        let now = Utc::now();
        auth::queries::delete_started_before(&self.db, now - AUTH_TTL).await?;
        refresh::queries::delete_expired(&self.db, now).await
    }
}
