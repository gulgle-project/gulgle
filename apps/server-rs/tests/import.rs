//! The MongoDB import, against the MongoDB from docker-compose.yaml (or
//! `MONGO_TEST_URL`) and a fresh Postgres database from `sqlx::test`.

mod common;

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bson::oid::ObjectId;
use bson::{DateTime, doc};
use common::{TestApp, settings};
use gulgle_server::import::{ImportCounts, import_from_mongo};
use gulgle_server::refresh::hash_token;
use sqlx::PgPool;
use uuid::Uuid;

/// Without a database name; each test adds its own.
const DEFAULT_MONGO_TEST_URL: &str = "mongodb://root:pass@localhost:27017";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// A fresh MongoDB database, and the URL the importer reads it from.
async fn mongo() -> (mongodb::Database, String) {
    let base = std::env::var("MONGO_TEST_URL").unwrap_or_else(|_| DEFAULT_MONGO_TEST_URL.into());
    let name = format!("import_{}", Uuid::new_v4().simple());
    let url = format!("{base}/{name}?authSource=admin&serverSelectionTimeoutMS=3000");
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database(&name);
    db.run_command(doc! { "ping": 1 })
        .await
        .expect("MongoDB is not reachable: run `docker compose up -d --wait` in apps/server-rs or set MONGO_TEST_URL");
    (db, url)
}

/// A refresh token as the server issues it, and its stored hash.
fn refresh_token() -> (String, String, String) {
    let selector = Uuid::new_v4().to_string();
    let token = format!("{selector}.{}", URL_SAFE_NO_PAD.encode([7u8; 32]));
    let hash = hash_token(&token);
    (selector, token, hash)
}

fn at(offset_ms: i64) -> DateTime {
    DateTime::from_millis(DateTime::now().timestamp_millis() + offset_ms)
}

#[sqlx::test]
async fn imports_users_settings_and_usable_sessions(db: PgPool) {
    let (mongo, url) = mongo().await;
    let alice = ObjectId::new();
    let bob = ObjectId::new();
    mongo
        .collection("user")
        .insert_many([
            // A user from before external ids were stored as strings.
            doc! { "_id": alice, "provider": "github", "externalId": 4242_f64, "displayName": "Alice", "email": "a@example.com" },
            doc! { "_id": bob, "provider": "github", "externalId": "77" },
        ])
        .await
        .unwrap();
    let stored = bson::to_document(&settings("2026-12-01T10:00:00.123Z")).unwrap();
    let mut alice_settings = stored.clone();
    alice_settings.insert("userId", alice.to_hex());
    alice_settings.insert(
        "lastModified",
        DateTime::parse_rfc3339_str("2026-12-01T10:00:00.123Z").unwrap(),
    );
    mongo
        .collection("settings")
        .insert_many([
            alice_settings,
            doc! { "userId": ObjectId::new().to_hex(), "customBangs": [], "lastModified": at(0) },
        ])
        .await
        .unwrap();

    // Alice's session rotated once: the old token is kept to detect replay.
    let (old_selector, old_token, old_hash) = refresh_token();
    let (selector, token, hash) = refresh_token();
    let family = Uuid::new_v4().to_string();
    let (revoked_selector, _, revoked_hash) = refresh_token();
    let (expired_selector, _, expired_hash) = refresh_token();
    let session = |id: &str, selector: &str, hash: &str, expires_at: DateTime| {
        doc! {
            "familyId": id, "userId": alice.to_hex(), "expiresAt": expires_at, "createdAt": at(-DAY_MS),
            "current": { "selector": selector, "tokenHash": hash, "createdAt": at(-1000) },
        }
    };
    let mut revoked = session(
        &Uuid::new_v4().to_string(),
        &revoked_selector,
        &revoked_hash,
        at(DAY_MS),
    );
    revoked.insert("revokedAt", at(-1000));
    mongo
        .collection("refreshTokenFamily")
        .insert_many([
            session(&family, &selector, &hash, at(29 * DAY_MS)),
            revoked,
            session(&Uuid::new_v4().to_string(), &expired_selector, &expired_hash, at(-1000)),
        ])
        .await
        .unwrap();
    let record = |selector: &str, hash: &str| {
        doc! {
            "selector": selector, "tokenHash": hash, "familyId": &family,
            "expiresAt": at(29 * DAY_MS), "createdAt": at(-DAY_MS),
        }
    };
    mongo
        .collection("refreshToken")
        .insert_many([record(&old_selector, &old_hash), record(&selector, &hash)])
        .await
        .unwrap();

    let counts = import_from_mongo(&db, &url).await.unwrap().unwrap();
    assert_eq!(
        counts,
        ImportCounts {
            users: 2,
            settings: 1,
            families: 1,
            tokens: 2
        }
    );

    let users: Vec<(String, Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT external_id, display_name, email, legacy_object_id FROM users ORDER BY external_id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        users,
        [
            (
                "4242".into(),
                Some("Alice".into()),
                Some("a@example.com".into()),
                alice.to_hex()
            ),
            ("77".into(), None, None, bob.to_hex()),
        ]
    );

    // The session from MongoDB refreshes, and its new access token reads the
    // imported settings.
    let app = TestApp::new(db.clone()).await;
    let refreshed = app.refresh_with_cookie(&token).await;
    assert_eq!(refreshed.status, StatusCode::OK);
    let access_token = refreshed.json()["accessToken"].as_str().unwrap().to_string();
    let pulled = app.get("/api/settings/v1.0", Some(&access_token)).await;
    assert_eq!(pulled.json(), settings("2026-12-01T10:00:00.123Z"));
    let me = app.get("/api/user/v1.0/current", Some(&access_token)).await;
    assert_eq!(me.json()["displayName"], "Alice");

    // Replaying the token from before the import's last rotation ends the session.
    assert_eq!(
        app.refresh_with_cookie(&old_token).await.status,
        StatusCode::UNAUTHORIZED
    );
    let successor = refreshed.cookie("gulgle-refresh").unwrap();
    assert_eq!(
        app.refresh_with_cookie(&successor).await.status,
        StatusCode::UNAUTHORIZED
    );

    // A second start does nothing.
    assert_eq!(import_from_mongo(&db, &url).await.unwrap(), None);
}

#[sqlx::test]
async fn refuses_to_import_into_a_database_with_users(db: PgPool) {
    let (mongo, url) = mongo().await;
    mongo
        .collection("user")
        .insert_one(doc! { "provider": "github", "externalId": "1" })
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (provider, external_id) VALUES ('github', '2')")
        .execute(&db)
        .await
        .unwrap();

    let error = import_from_mongo(&db, &url).await.unwrap_err();
    assert!(error.to_string().contains("already has rows"), "{error}");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[sqlx::test]
async fn a_failed_import_leaves_nothing_behind(db: PgPool) {
    let (mongo, url) = mongo().await;
    mongo
        .collection("user")
        .insert_many([
            doc! { "provider": "github", "externalId": "1" },
            doc! { "provider": "github", "externalId": true },
        ])
        .await
        .unwrap();

    assert!(import_from_mongo(&db, &url).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let done: i64 = sqlx::query_scalar("SELECT count(*) FROM mongo_import")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(done, 0);
}
