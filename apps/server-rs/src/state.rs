use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::config::Config;
use crate::refresh::{PgRefreshSessionStore, RefreshTokenService};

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
        let db = PgPoolOptions::new()
            .max_connections(5)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&config.database_url)
            .await?;
        sqlx::migrate!().run(&db).await?;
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

    pub async fn ping(&self) -> sqlx::Result<()> {
        sqlx::query!("SELECT 1 AS one").fetch_one(&self.db).await.map(|_| ())
    }

    /// Deletes logins and sessions that can no longer be used. Lookups already
    /// ignore them; this only keeps the tables small.
    pub async fn delete_expired(&self) -> sqlx::Result<()> {
        let now = Utc::now();
        sqlx::query!("DELETE FROM oauth_logins WHERE created_at < $1", now - AUTH_TTL)
            .execute(&self.db)
            .await?;
        // Deleting a family also deletes its tokens.
        sqlx::query!("DELETE FROM refresh_token_families WHERE expires_at < $1", now)
            .execute(&self.db)
            .await?;
        Ok(())
    }
}
