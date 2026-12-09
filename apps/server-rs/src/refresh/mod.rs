mod mongo;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bson::DateTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use mongo::{MongoRefreshSessionStore, ensure_refresh_session_indexes};

pub const ACCESS_TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
pub const REFRESH_TOKEN_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshTokenRecord {
    pub selector: String,
    pub token_hash: String,
    pub family_id: String,
    pub expires_at: DateTime,
    pub created_at: DateTime,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshTokenReplacement {
    pub selector: String,
    pub token_hash: String,
    pub created_at: DateTime,
}

/// A refresh token family is one login session: the chain of refresh tokens
/// produced by rotation, starting from the token issued at login. Only the
/// `current` (most recently issued) token is valid. If an older token from the
/// chain is ever presented again, it has been replayed - likely stolen - and
/// the whole family is revoked, ending that session on every copy of the token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshTokenFamily {
    pub family_id: String,
    pub user_id: String,
    pub expires_at: DateTime,
    pub created_at: DateTime,
    pub current: RefreshTokenReplacement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<DateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshRotation {
    Rotated { user_id: String },
    Rejected,
}

pub struct TokenRef<'a> {
    pub selector: &'a str,
    pub token_hash: &'a str,
}

pub trait RefreshSessionStore: Send + Sync {
    fn create(
        &self,
        family: &RefreshTokenFamily,
        token: &RefreshTokenRecord,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    fn rotate(
        &self,
        current: TokenRef<'_>,
        replacement: &RefreshTokenReplacement,
        now: DateTime,
    ) -> impl Future<Output = anyhow::Result<RefreshRotation>> + Send;

    fn revoke(&self, token: TokenRef<'_>, now: DateTime) -> impl Future<Output = anyhow::Result<()>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotated {
    pub token: String,
    pub user_id: String,
}

pub type Clock = Arc<dyn Fn() -> DateTime + Send + Sync>;

pub struct RefreshTokenService<S> {
    store: S,
    now: Clock,
}

impl<S: RefreshSessionStore> RefreshTokenService<S> {
    pub fn new(store: S) -> Self {
        Self::with_clock(store, Arc::new(DateTime::now))
    }

    pub fn with_clock(store: S, now: Clock) -> Self {
        Self { store, now }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub async fn create(&self, user_id: &str) -> anyhow::Result<String> {
        let token = OpaqueToken::generate();
        let now = (self.now)();
        let expires_at = add(now, REFRESH_TOKEN_TTL);
        let family_id = uuid::Uuid::new_v4().to_string();
        let token_hash = hash_token(&token.value);
        let family = RefreshTokenFamily {
            family_id: family_id.clone(),
            user_id: user_id.to_string(),
            created_at: now,
            expires_at,
            current: RefreshTokenReplacement {
                selector: token.selector.clone(),
                token_hash: token_hash.clone(),
                created_at: now,
            },
            revoked_at: None,
        };
        let record = RefreshTokenRecord {
            selector: token.selector,
            token_hash,
            family_id,
            created_at: now,
            expires_at,
        };
        self.store.create(&family, &record).await?;
        Ok(token.value)
    }

    pub async fn rotate(&self, token: Option<&str>) -> anyhow::Result<Option<Rotated>> {
        let Some(parsed) = OpaqueToken::parse(token) else {
            return Ok(None);
        };

        let now = (self.now)();
        let replacement = OpaqueToken::generate();
        let result = self
            .store
            .rotate(
                TokenRef {
                    selector: &parsed.selector,
                    token_hash: &hash_token(&parsed.value),
                },
                &RefreshTokenReplacement {
                    selector: replacement.selector,
                    token_hash: hash_token(&replacement.value),
                    created_at: now,
                },
                now,
            )
            .await?;
        Ok(match result {
            RefreshRotation::Rotated { user_id } => Some(Rotated {
                token: replacement.value,
                user_id,
            }),
            RefreshRotation::Rejected => None,
        })
    }

    pub async fn revoke(&self, token: Option<&str>) -> anyhow::Result<()> {
        if let Some(parsed) = OpaqueToken::parse(token) {
            let token_hash = hash_token(&parsed.value);
            self.store
                .revoke(
                    TokenRef {
                        selector: &parsed.selector,
                        token_hash: &token_hash,
                    },
                    (self.now)(),
                )
                .await?;
        }
        Ok(())
    }
}

/// This is the standard split-token (selector + secret) pattern for opaque
/// tokens, not an invented format. The random UUID selector enables an indexed
/// database lookup, while the 32 random secret bytes provide the entropy. Only
/// the SHA-256 hash of the full token is stored, so a database leak exposes no
/// usable tokens. No signature is needed for tamper protection: the token is an
/// opaque reference, and any modification changes its hash, so lookup and
/// rotation fail.
struct OpaqueToken {
    selector: String,
    value: String,
}

impl OpaqueToken {
    fn generate() -> Self {
        let selector = uuid::Uuid::new_v4().to_string();
        let mut secret = [0u8; 32];
        rand::fill(&mut secret);
        let value = format!("{selector}.{}", URL_SAFE_NO_PAD.encode(secret));
        Self { selector, value }
    }

    fn parse(token: Option<&str>) -> Option<Self> {
        let token = token?;
        let mut parts = token.split('.');
        let (selector, secret) = (parts.next()?, parts.next()?);
        (!selector.is_empty() && !secret.is_empty() && parts.next().is_none()).then(|| Self {
            selector: selector.to_string(),
            value: token.to_string(),
        })
    }
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn add(time: DateTime, duration: Duration) -> DateTime {
    DateTime::from_millis(time.timestamp_millis() + duration.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct State {
        families: Vec<RefreshTokenFamily>,
        tokens: Vec<RefreshTokenRecord>,
    }

    /// Each operation holds the lock for its whole duration, so it is atomic
    /// like the compare-and-set the Mongo store relies on.
    #[derive(Default)]
    struct MemoryStore(Mutex<State>);

    impl RefreshSessionStore for MemoryStore {
        async fn create(&self, family: &RefreshTokenFamily, token: &RefreshTokenRecord) -> anyhow::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.families.push(family.clone());
            state.tokens.push(token.clone());
            Ok(())
        }

        async fn rotate(
            &self,
            current: TokenRef<'_>,
            replacement: &RefreshTokenReplacement,
            now: DateTime,
        ) -> anyhow::Result<RefreshRotation> {
            let mut state = self.0.lock().unwrap();
            if let Some(family) = state.families.iter_mut().find(|family| {
                family.current.selector == current.selector
                    && family.current.token_hash == current.token_hash
                    && family.revoked_at.is_none()
                    && family.expires_at > now
            }) {
                family.current = replacement.clone();
                let (family_id, expires_at, user_id) =
                    (family.family_id.clone(), family.expires_at, family.user_id.clone());
                state.tokens.push(RefreshTokenRecord {
                    selector: replacement.selector.clone(),
                    token_hash: replacement.token_hash.clone(),
                    family_id,
                    expires_at,
                    created_at: replacement.created_at,
                });
                return Ok(RefreshRotation::Rotated { user_id });
            }
            revoke_family_of(&mut state, current, now);
            Ok(RefreshRotation::Rejected)
        }

        async fn revoke(&self, token: TokenRef<'_>, now: DateTime) -> anyhow::Result<()> {
            revoke_family_of(&mut self.0.lock().unwrap(), token, now);
            Ok(())
        }
    }

    fn revoke_family_of(state: &mut State, token: TokenRef<'_>, now: DateTime) {
        let family_id = state
            .tokens
            .iter()
            .find(|record| record.selector == token.selector && record.token_hash == token.token_hash)
            .map(|record| record.family_id.clone());
        if let Some(family) = state
            .families
            .iter_mut()
            .find(|family| Some(&family.family_id) == family_id.as_ref())
        {
            family.revoked_at.get_or_insert(now);
        }
    }

    fn service() -> RefreshTokenService<MemoryStore> {
        RefreshTokenService::new(MemoryStore::default())
    }

    fn state(service: &RefreshTokenService<MemoryStore>) -> std::sync::MutexGuard<'_, State> {
        service.store().0.lock().unwrap()
    }

    #[tokio::test]
    async fn rotates_a_valid_refresh_token_and_preserves_its_user() {
        let service = service();
        let token = service.create("user-123").await.unwrap();
        let rotated = service.rotate(Some(&token)).await.unwrap().unwrap();
        assert_eq!(rotated.user_id, "user-123");
        assert_ne!(rotated.token, token);
        let state = state(&service);
        assert_eq!(state.tokens.len(), 2);
        assert_ne!(state.families[0].current.selector, token.split('.').next().unwrap());
    }

    #[tokio::test]
    async fn stores_only_a_sha256_hash_of_an_opaque_token_with_256_bits_of_secret_entropy() {
        let service = service();
        let token = service.create("user-123").await.unwrap();
        let secret = token.split('.').nth(1).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(secret).unwrap().len(), 32);
        let state = state(&service);
        assert_eq!(state.tokens[0].token_hash, hash_token(&token));
        assert!(!format!("{:?}{:?}", state.families, state.tokens).contains(&token));
    }

    #[tokio::test]
    async fn expires_a_whole_refresh_family_after_its_bounded_lifetime() {
        let now = Arc::new(Mutex::new(DateTime::parse_rfc3339_str("2026-01-01T00:00:00Z").unwrap()));
        let clock_now = now.clone();
        let service =
            RefreshTokenService::with_clock(MemoryStore::default(), Arc::new(move || *clock_now.lock().unwrap()));
        let token = service.create("user-123").await.unwrap();
        let later = add(*now.lock().unwrap(), REFRESH_TOKEN_TTL + Duration::from_millis(1));
        *now.lock().unwrap() = later;
        assert_eq!(service.rotate(Some(&token)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn replay_revokes_the_entire_family() {
        let service = service();
        let token = service.create("user-123").await.unwrap();
        let rotated = service.rotate(Some(&token)).await.unwrap().unwrap();
        assert_eq!(service.rotate(Some(&token)).await.unwrap(), None);
        assert_eq!(service.rotate(Some(&rotated.token)).await.unwrap(), None);
        assert!(state(&service).families[0].revoked_at.is_some());
    }

    #[tokio::test]
    async fn two_server_instances_cannot_leave_a_successor_valid_after_an_interleaved_replay() {
        let store = Arc::new(MemoryStore::default());
        let instance_a = RefreshTokenService::new(SharedStore(store.clone()));
        let instance_b = RefreshTokenService::new(SharedStore(store.clone()));
        let token = instance_a.create("user-123").await.unwrap();

        // These services have no shared in-process lock. Exactly one CAS can replace
        // the family current token; the loser then atomically revokes that family.
        let (first, second) = tokio::join!(instance_a.rotate(Some(&token)), instance_b.rotate(Some(&token)));
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(usize::from(first.is_some()) + usize::from(second.is_some()), 1);
        let successor = first.or(second).unwrap();
        assert_eq!(instance_a.rotate(Some(&successor.token)).await.unwrap(), None);
        assert!(store.0.lock().unwrap().families[0].revoked_at.is_some());
    }

    #[tokio::test]
    async fn rejects_malformed_or_unknown_refresh_tokens() {
        let service = service();
        assert_eq!(service.rotate(Some("not-a-refresh-token")).await.unwrap(), None);
        assert_eq!(service.rotate(Some("a.b.c")).await.unwrap(), None);
        assert_eq!(service.rotate(Some("unknown.selector")).await.unwrap(), None);
        assert_eq!(service.rotate(None).await.unwrap(), None);
    }

    struct SharedStore(Arc<MemoryStore>);

    impl RefreshSessionStore for SharedStore {
        async fn create(&self, family: &RefreshTokenFamily, token: &RefreshTokenRecord) -> anyhow::Result<()> {
            self.0.create(family, token).await
        }

        async fn rotate(
            &self,
            current: TokenRef<'_>,
            replacement: &RefreshTokenReplacement,
            now: DateTime,
        ) -> anyhow::Result<RefreshRotation> {
            self.0.rotate(current, replacement, now).await
        }

        async fn revoke(&self, token: TokenRef<'_>, now: DateTime) -> anyhow::Result<()> {
            self.0.revoke(token, now).await
        }
    }
}
