//! HTTP-level tests. `sqlx::test` gives each test a fresh, migrated database on
//! the server at `DATABASE_URL` (see docker-compose.yaml).

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{FRONTEND, GITHUB_ID, JWT_KEY, TestApp, request, settings};
use gulgle_server::auth::jwt;
use gulgle_server::refresh::{PgRefreshSessionStore, RefreshTokenService};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

#[sqlx::test]
async fn web_login_creates_the_user_and_a_cookie_session(db: PgPool) {
    let app = TestApp::new(db).await;
    app.mock_github(Some("Octo Cat")).await;

    let redirect = app.get("/api/auth/github", None).await;
    assert_eq!(redirect.status, StatusCode::FOUND);
    let location = reqwest::Url::parse(redirect.location()).unwrap();
    assert_eq!(location.path(), "/login/oauth/authorize");
    let query: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "client-id");
    assert_eq!(query["redirect_uri"], "http://localhost:8080/api/auth/github/callback");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["scope"], "user");
    let auth_code = redirect.cookie("sso-auth-code").unwrap();
    assert_eq!(query["state"], auth_code);
    assert_eq!(
        redirect.set_cookies(),
        [format!("sso-auth-code={auth_code}; HttpOnly; Path=/; SameSite=Lax")]
    );

    let callback = app.callback(&auth_code, &auth_code).await;
    assert_eq!(callback.status, StatusCode::FOUND);
    assert_eq!(callback.location(), format!("{FRONTEND}/#/auth/success"));
    let cookies = callback.set_cookies();
    assert_eq!(cookies[0], "sso-auth-code=; HttpOnly; Path=/; Max-Age=0; SameSite=Lax");
    assert!(cookies[1].ends_with("; HttpOnly; Path=/api/auth; Max-Age=2592000; SameSite=Strict"));

    let (external_id, display_name): (String, String) = sqlx::query_as("SELECT external_id, display_name FROM users")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(external_id, GITHUB_ID.to_string());
    assert_eq!(display_name, "Octo Cat");
    assert_eq!(app.count("oauth_logins").await, 0, "the login record is single-use");

    let refreshed = app
        .refresh_with_cookie(&callback.cookie("gulgle-refresh").unwrap())
        .await;
    assert_eq!(refreshed.status, StatusCode::OK);
    let body = refreshed.json();
    assert!(
        body.get("refreshToken").is_none(),
        "cookie clients get no token in the body"
    );
    let me = app.get("/api/user/v1.0/current", body["accessToken"].as_str()).await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(
        me.json(),
        json!({ "displayName": "Octo Cat", "email": "octo@example.com" })
    );
}

#[sqlx::test]
async fn callback_rejects_a_state_that_does_not_match_the_cookie(db: PgPool) {
    let app = TestApp::new(db).await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, _) = app.start_login("web").await;

    let response = app.callback(&auth_code, "forged").await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.count("users").await, 0);
    assert_eq!(app.count("oauth_logins").await, 1);
}

#[sqlx::test]
async fn callback_cannot_be_replayed(db: PgPool) {
    let app = TestApp::new(db).await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, state) = app.start_login("web").await;

    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::FOUND);
    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn callback_rejects_a_login_older_than_ten_minutes(db: PgPool) {
    let app = TestApp::new(db).await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, state) = app.start_login("web").await;
    sqlx::query("UPDATE oauth_logins SET created_at = now() - interval '11 minutes'")
        .execute(&app.state.db)
        .await
        .unwrap();

    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.count("users").await, 0);
}

#[sqlx::test]
async fn ios_login_returns_both_tokens_and_rotates_through_the_body(db: PgPool) {
    let app = TestApp::new(db).await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, state) = app.start_login("ios").await;

    let callback = app.callback(&auth_code, &state).await;
    let location = callback.location();
    let fragment = location.strip_prefix("gulgle://auth/callback#").unwrap();
    let params: std::collections::HashMap<_, _> = fragment.split('&').filter_map(|pair| pair.split_once('=')).collect();
    assert_eq!(params["refresh_token"], callback.cookie("gulgle-refresh").unwrap());
    let me = app.get("/api/user/v1.0/current", Some(params["token"])).await;
    assert_eq!(me.status, StatusCode::OK);

    let mut request = request(
        Method::POST,
        "/api/auth/refresh",
        None,
        Body::from(json!({ "refreshToken": params["refresh_token"] }).to_string()),
    );
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let refreshed = app.send(request).await;
    assert_eq!(refreshed.status, StatusCode::OK);
    let body = refreshed.json();
    assert_eq!(
        body["refreshToken"].as_str().unwrap(),
        refreshed.cookie("gulgle-refresh").unwrap()
    );
}

#[sqlx::test]
async fn logging_in_again_keeps_the_user_and_updates_its_profile(db: PgPool) {
    let app = TestApp::new(db).await;
    app.login().await;
    let first: Uuid = sqlx::query_scalar("SELECT id FROM users")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    app.github.reset().await;
    app.mock_github(Some("New Name")).await;
    let (auth_code, state) = app.start_login("web").await;
    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::FOUND);

    let (id, display_name): (Uuid, String) = sqlx::query_as("SELECT id, display_name FROM users")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(id, first);
    assert_eq!(display_name, "New Name");
}

#[sqlx::test]
async fn refresh_replay_revokes_the_session_and_logout_ends_it(db: PgPool) {
    let app = TestApp::new(db).await;
    let (_, refresh_token) = app.login().await;

    let rotated = app.refresh_with_cookie(&refresh_token).await;
    assert_eq!(rotated.status, StatusCode::OK);
    let replayed = app.refresh_with_cookie(&refresh_token).await;
    assert_eq!(replayed.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        replayed.set_cookies(),
        ["gulgle-refresh=; HttpOnly; Path=/api/auth; Max-Age=0; SameSite=Strict"]
    );
    let successor = rotated.cookie("gulgle-refresh").unwrap();
    assert_eq!(
        app.refresh_with_cookie(&successor).await.status,
        StatusCode::UNAUTHORIZED
    );

    let (_, refresh_token) = app.login().await;
    let mut logout = request(Method::POST, "/api/auth/logout", None, Body::empty());
    logout.headers_mut().insert(
        header::COOKIE,
        format!("gulgle-refresh={refresh_token}").parse().unwrap(),
    );
    assert_eq!(app.send(logout).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        app.refresh_with_cookie(&refresh_token).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn concurrent_rotations_against_postgres_leave_no_valid_successor(db: PgPool) {
    let app = TestApp::new(db).await;
    app.login().await;
    let user_id: Uuid = sqlx::query_scalar("SELECT id FROM users")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let instance_a = RefreshTokenService::new(PgRefreshSessionStore::new(app.state.db.clone()));
    let instance_b = RefreshTokenService::new(PgRefreshSessionStore::new(app.state.db.clone()));
    let token = instance_a.create(user_id).await.unwrap();

    let (first, second) = tokio::join!(instance_a.rotate(Some(&token)), instance_b.rotate(Some(&token)));
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(usize::from(first.is_some()) + usize::from(second.is_some()), 1);
    let successor = first.or(second).unwrap();
    assert_eq!(instance_a.rotate(Some(&successor.token)).await.unwrap(), None);
    let revoked: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM refresh_token_families f JOIN refresh_tokens t ON t.family_id = f.id
         WHERE t.selector = $1",
    )
    .bind(token.split('.').next().unwrap())
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert!(revoked);
}

#[sqlx::test]
async fn protected_routes_reject_missing_or_invalid_tokens(db: PgPool) {
    let app = TestApp::new(db).await;
    assert_eq!(
        app.get("/api/settings/v1.0", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.get("/api/settings/v1.0", Some("not-a-jwt")).await.status,
        StatusCode::UNAUTHORIZED
    );
    let mut basic = request(Method::GET, "/api/user/v1.0/current", None, Body::empty());
    basic
        .headers_mut()
        .insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
    assert_eq!(app.send(basic).await.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn settings_sync_creates_defaults_accepts_newer_and_rejects_older_versions(db: PgPool) {
    let app = TestApp::new(db).await;
    let (token, _) = app.login().await;

    let pulled = app.get("/api/settings/v1.0", Some(&token)).await;
    assert_eq!(pulled.status, StatusCode::OK);
    let body = pulled.json();
    assert_eq!(body["customBangs"], json!([]));
    assert_eq!(body["defaultBang"], Value::Null);
    assert!(body["lastModified"].as_str().unwrap().ends_with('Z'));

    let newer = app.put_settings(&token, settings("2099-01-01T00:00:00Z")).await;
    assert_eq!(newer.status, StatusCode::OK);
    assert_eq!(newer.json()["lastModified"], "2099-01-01T00:00:00.000Z");

    let older = app.put_settings(&token, settings("2098-01-01T00:00:00.000Z")).await;
    assert_eq!(older.status, StatusCode::CONFLICT);
    assert_eq!(older.text(), "Conflict");

    let pulled = app.get("/api/settings/v1.0", Some(&token)).await.json();
    assert_eq!(pulled, settings("2099-01-01T00:00:00.000Z"));
    assert_eq!(app.count("settings").await, 1);
}

#[sqlx::test]
async fn settings_push_rejects_an_invalid_body_with_400(db: PgPool) {
    let app = TestApp::new(db).await;
    let (token, _) = app.login().await;
    let mut invalid = settings("2099-01-01T00:00:00Z");
    invalid["customBangs"][0]["c"] = json!(false);
    assert_eq!(app.put_settings(&token, invalid).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        app.put_settings(&token, json!({ "customBangs": [] })).await.status,
        StatusCode::BAD_REQUEST
    );
}

#[sqlx::test]
async fn settings_push_accepts_bodies_above_axums_default_limit(db: PgPool) {
    let app = TestApp::new(db).await;
    let (token, _) = app.login().await;
    let mut large = settings("2099-01-01T00:00:00Z");
    let bang = large["customBangs"][0].clone();
    large["customBangs"] = (0..30_000)
        .map(|i| {
            let mut bang = bang.clone();
            bang["t"] = json!(format!("bang{i}"));
            bang
        })
        .collect();
    assert!(large.to_string().len() > 2 * 1024 * 1024);
    assert_eq!(app.put_settings(&token, large).await.status, StatusCode::OK);
}

#[sqlx::test]
async fn concurrent_pushes_keep_the_newest_version(db: PgPool) {
    let app = TestApp::new(db).await;
    let (token, _) = app.login().await;

    let pushes = (1..=9).map(|day| {
        let (app, token) = (&app, &token);
        async move {
            app.put_settings(token, settings(&format!("2099-01-0{day}T00:00:00Z")))
                .await
                .status
        }
    });
    let statuses = futures_util::future::join_all(pushes).await;
    assert!(
        statuses
            .iter()
            .all(|status| [StatusCode::OK, StatusCode::CONFLICT].contains(status))
    );

    let pulled = app.get("/api/settings/v1.0", Some(&token)).await.json();
    assert_eq!(pulled["lastModified"], "2099-01-09T00:00:00.000Z");
    assert_eq!(app.count("settings").await, 1);
}

#[sqlx::test]
async fn deleting_the_account_removes_all_data_and_is_idempotent(db: PgPool) {
    let app = TestApp::new(db).await;
    let (token, _) = app.login().await;
    assert_eq!(
        app.put_settings(&token, settings("2099-01-01T00:00:00Z")).await.status,
        StatusCode::OK
    );

    let delete = || {
        app.send(request(
            Method::DELETE,
            "/api/user/v1.0/current",
            Some(&token),
            Body::empty(),
        ))
    };
    assert_eq!(delete().await.status, StatusCode::NO_CONTENT);
    for table in ["users", "settings", "refresh_token_families", "refresh_tokens"] {
        assert_eq!(app.count(table).await, 0, "{table} still has rows");
    }
    assert_eq!(delete().await.status, StatusCode::NO_CONTENT);
    // The access token is still valid, but its user is gone.
    assert_eq!(
        app.get("/api/settings/v1.0", Some(&token)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn unknown_routes_and_methods_are_404_and_health_checks_the_database(db: PgPool) {
    let app = TestApp::new(db).await;
    let missing = app.get("/nope", None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.text(), "Not Found");
    let wrong_method = app
        .send(request(Method::PATCH, "/api/settings/v1.0", None, Body::empty()))
        .await;
    assert_eq!(wrong_method.status, StatusCode::NOT_FOUND);
    assert_eq!(app.get("/healthz", None).await.status, StatusCode::NO_CONTENT);
}

#[sqlx::test]
async fn cors_allows_only_the_frontend_origin_with_credentials(db: PgPool) {
    let app = TestApp::new(db).await;
    let preflight = |origin: &str| {
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/settings/v1.0")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "PUT")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization,content-type")
            .body(Body::empty())
            .unwrap()
    };

    let allowed = app.send(preflight(FRONTEND)).await;
    assert!(allowed.status.is_success());
    assert_eq!(allowed.headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], FRONTEND);
    assert_eq!(allowed.headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");

    let denied = app.send(preflight("https://evil.example")).await;
    assert!(denied.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
}

#[sqlx::test]
async fn access_tokens_for_mongodb_user_ids_are_rejected_so_clients_refresh(db: PgPool) {
    let app = TestApp::new(db).await;
    let legacy = jwt::create_token(JWT_KEY, "6740a1b2c3d4e5f601234567").unwrap();
    assert_eq!(
        app.get("/api/settings/v1.0", Some(&legacy)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn deleting_expired_rows_keeps_usable_ones(db: PgPool) {
    let app = TestApp::new(db).await;
    let (_, refresh_token) = app.login().await;
    app.start_login("web").await;
    app.start_login("web").await;
    sqlx::query("UPDATE oauth_logins SET created_at = now() - interval '11 minutes' WHERE ctid IN (SELECT ctid FROM oauth_logins LIMIT 1)")
        .execute(&app.state.db)
        .await
        .unwrap();
    app.login().await;
    sqlx::query("UPDATE refresh_token_families SET expires_at = now() - interval '1 second' WHERE ctid IN (SELECT ctid FROM refresh_token_families ORDER BY created_at DESC LIMIT 1)")
        .execute(&app.state.db)
        .await
        .unwrap();

    app.state.delete_expired().await.unwrap();
    assert_eq!(app.count("oauth_logins").await, 1);
    assert_eq!(app.count("refresh_token_families").await, 1);
    assert_eq!(app.refresh_with_cookie(&refresh_token).await.status, StatusCode::OK);
}
