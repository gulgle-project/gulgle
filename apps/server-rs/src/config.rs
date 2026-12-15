use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

const MIN_JWT_KEY_BYTES: usize = 32;

/// Runtime configuration, read once at startup so a missing variable fails
/// the process immediately instead of on the first request that needs it.
#[derive(Clone)]
pub struct Config {
    pub listen_host: String,
    pub listen_port: u16,
    pub database_url: String,
    /// Set during the move from MongoDB: the database to import at startup.
    pub mongo_import_url: Option<String>,
    pub base_url: String,
    pub base_frontend_url: String,
    /// HS256 key: the base64-decoded `JWT_SECRET`.
    pub jwt_key: Vec<u8>,
    pub github_client_id: String,
    pub github_client_secret: String,
    /// Overridable so tests can point the OAuth flow at a mock server.
    pub github_oauth_url: String,
    pub github_api_url: String,
    /// `NODE_ENV` unset or `development`. Kept under the Node name so the
    /// deployed environment works unchanged.
    pub dev_env: bool,
}

impl Config {
    /// Loads `.env.local`, then `.env`; variables that are already set win.
    pub fn from_env() -> anyhow::Result<Self> {
        let _ = dotenvy::from_filename(".env.local");
        let _ = dotenvy::from_filename(".env");
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let require = |name: &str| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .with_context(|| format!("Variable {name} was not present!"))
        };

        let listen_port = require("LISTEN_PORT")?
            .parse()
            .context("LISTEN_PORT must be a number")?;
        let node_env = lookup("NODE_ENV");

        Ok(Self {
            listen_host: require("LISTEN_HOST")?,
            listen_port,
            database_url: require("DATABASE_URL")?,
            mongo_import_url: lookup("MONGO_IMPORT_URL").filter(|value| !value.is_empty()),
            base_url: require("BASE_URL")?,
            base_frontend_url: require("BASE_FRONTEND_URL")?,
            jwt_key: decode_jwt_secret(&require("JWT_SECRET")?)?,
            github_client_id: require("GITHUB_CLIENT_ID")?,
            github_client_secret: require("GITHUB_CLIENT_SECRET")?,
            github_oauth_url: lookup("GITHUB_OAUTH_URL").unwrap_or_else(|| "https://github.com".into()),
            github_api_url: lookup("GITHUB_API_URL").unwrap_or_else(|| "https://api.github.com".into()),
            dev_env: matches!(node_env.as_deref(), None | Some("development")),
        })
    }
}

fn decode_jwt_secret(secret: &str) -> anyhow::Result<Vec<u8>> {
    let key = STANDARD
        .decode(secret.trim())
        .context("JWT_SECRET must be base64 (generate one with `openssl rand -base64 32`)")?;
    if key.len() < MIN_JWT_KEY_BYTES {
        bail!(
            "JWT_SECRET must decode to at least {MIN_JWT_KEY_BYTES} bytes, got {}",
            key.len()
        );
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_with(secret: &'static str) -> impl Fn(&str) -> Option<String> {
        move |name| {
            let value = match name {
                "LISTEN_HOST" => "127.0.0.1",
                "LISTEN_PORT" => "8080",
                "DATABASE_URL" => "postgres://localhost/gulgle",
                "BASE_URL" => "http://localhost:8080",
                "BASE_FRONTEND_URL" => "http://localhost:5173",
                "JWT_SECRET" => secret,
                "GITHUB_CLIENT_ID" => "id",
                "GITHUB_CLIENT_SECRET" => "secret",
                _ => return None,
            };
            Some(value.to_string())
        }
    }

    #[test]
    fn decodes_a_base64_jwt_secret() {
        let config = Config::from_lookup(lookup_with("VHhEwqgRNZWwYZCl8aOfQ/VDVIl+yBuQtR+VbdUMxmA=")).unwrap();
        assert_eq!(config.jwt_key.len(), 32);
        assert!(config.dev_env);
    }

    #[test]
    fn rejects_a_jwt_secret_that_is_not_base64() {
        assert!(Config::from_lookup(lookup_with("not base64 at all!")).is_err());
    }

    #[test]
    fn rejects_a_jwt_secret_shorter_than_32_bytes() {
        // 16 bytes
        assert!(Config::from_lookup(lookup_with("AAAAAAAAAAAAAAAAAAAAAA==")).is_err());
    }
}
