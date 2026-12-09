//! HTTP-level tests against a real MongoDB with GitHub replaced by a wiremock
//! server. Each test uses its own database on the server at `MONGO_TEST_URL`
//! (default: the one from `docker compose up -d --wait`).

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use bson::{Bson, Document, doc};
use gulgle_server::config::Config;
use gulgle_server::refresh::{MongoRefreshSessionStore, RefreshTokenService};
use gulgle_server::routes::router;
use gulgle_server::state::{AppState, SharedState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{body_string_contains, header as header_is, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FRONTEND: &str = "http://localhost:5173";
const GITHUB_ID: u64 = 4242;

/// Start it with `docker compose up -d --wait` (see docker-compose.yaml).
const DEFAULT_MONGO_TEST_URL: &str = "mongodb://root:pass@localhost:27017/?serverSelectionTimeoutMS=3000";

fn mongo_url() -> String {
    std::env::var("MONGO_TEST_URL").unwrap_or_else(|_| DEFAULT_MONGO_TEST_URL.into())
}

struct TestApp {
    app: Router,
    state: SharedState,
    github: MockServer,
}

struct TestResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl TestResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    fn location(&self) -> &str {
        self.headers[header::LOCATION].to_str().unwrap()
    }

    fn set_cookies(&self) -> Vec<&str> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect()
    }

    /// The value a `Set-Cookie` header assigns to `name`.
    fn cookie(&self, name: &str) -> Option<String> {
        self.set_cookies().into_iter().find_map(|cookie| {
            let value = cookie.strip_prefix(&format!("{name}="))?;
            Some(value.split(';').next().unwrap().to_string())
        })
    }
}

impl TestApp {
    async fn new() -> Self {
        let client = mongodb::Client::with_uri_str(mongo_url()).await.unwrap();
        let db = client.database(&format!("test_{}", uuid::Uuid::new_v4().simple()));
        db.run_command(doc! { "ping": 1 }).await.expect(
            "MongoDB is not reachable: run `docker compose up -d --wait` in apps/server-rs or set MONGO_TEST_URL",
        );
        let github = MockServer::start().await;
        let config = Config {
            listen_host: "127.0.0.1".into(),
            listen_port: 0,
            mongo_url: String::new(),
            base_url: "http://localhost:8080".into(),
            base_frontend_url: FRONTEND.into(),
            jwt_key: b"0123456789abcdef0123456789abcdef".to_vec(),
            github_client_id: "client-id".into(),
            github_client_secret: "client-secret".into(),
            github_oauth_url: github.uri(),
            github_api_url: github.uri(),
            dev_env: true,
        };
        let state = AppState::new(config, db).unwrap();
        state.prepare_database().await.unwrap();
        Self {
            app: router(state.clone()).unwrap(),
            state,
            github,
        }
    }

    async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
        TestResponse { status, headers, body }
    }

    async fn get(&self, uri: &str, token: Option<&str>) -> TestResponse {
        self.send(request(Method::GET, uri, token, Body::empty())).await
    }

    async fn put_settings(&self, token: &str, settings: Value) -> TestResponse {
        let mut request = request(
            Method::PUT,
            "/api/settings/v1.0",
            Some(token),
            Body::from(settings.to_string()),
        );
        request
            .headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        self.send(request).await
    }

    async fn mock_github(&self, name: Option<&str>) {
        Mock::given(method("POST"))
            .and(path("/login/oauth/access_token"))
            .and(body_string_contains("code=the-code"))
            .and(body_string_contains("code_verifier="))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "access_token": "gh-token" })))
            .mount(&self.github)
            .await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .and(header_is("authorization", "Bearer gh-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": GITHUB_ID, "name": name, "email": "octo@example.com"
            })))
            .mount(&self.github)
            .await;
    }

    /// Runs the redirect and returns the auth code cookie and the `state` sent to GitHub.
    async fn start_login(&self, platform: &str) -> (String, String) {
        let response = self.get(&format!("/api/auth/github?platform={platform}"), None).await;
        assert_eq!(response.status, StatusCode::FOUND);
        let auth_code = response.cookie("sso-auth-code").unwrap();
        let location = reqwest::Url::parse(response.location()).unwrap();
        let state = location
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        (auth_code, state)
    }

    async fn callback(&self, auth_code: &str, state: &str) -> TestResponse {
        let mut request = request(
            Method::GET,
            &format!("/api/auth/github/callback?code=the-code&state={state}"),
            None,
            Body::empty(),
        );
        request
            .headers_mut()
            .insert(header::COOKIE, format!("sso-auth-code={auth_code}").parse().unwrap());
        self.send(request).await
    }

    /// Logs in through the web flow and returns (access token, refresh token).
    async fn login(&self) -> (String, String) {
        self.mock_github(Some("Octo Cat")).await;
        let (auth_code, state) = self.start_login("web").await;
        let callback = self.callback(&auth_code, &state).await;
        assert_eq!(callback.status, StatusCode::FOUND);
        let refresh_token = callback.cookie("gulgle-refresh").unwrap();
        let refreshed = self.refresh_with_cookie(&refresh_token).await;
        assert_eq!(refreshed.status, StatusCode::OK);
        (
            refreshed.json()["accessToken"].as_str().unwrap().to_string(),
            refreshed.cookie("gulgle-refresh").unwrap(),
        )
    }

    async fn refresh_with_cookie(&self, token: &str) -> TestResponse {
        let mut request = request(Method::POST, "/api/auth/refresh", None, Body::empty());
        request
            .headers_mut()
            .insert(header::COOKIE, format!("gulgle-refresh={token}").parse().unwrap());
        self.send(request).await
    }

    async fn collection(&self, name: &str) -> Vec<Document> {
        use futures_util::TryStreamExt;
        let documents = self.state.db.collection::<Document>(name).find(doc! {}).await.unwrap();
        documents.try_collect().await.unwrap()
    }
}

fn request(method: Method, uri: &str, token: Option<&str>, body: Body) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(body).unwrap()
}

fn settings(last_modified: &str) -> Value {
    json!({
        "customBangs": [{ "t": "gh", "s": "GitHub", "u": "https://github.com/search?q={{{s}}}", "d": "github.com", "c": true }],
        "defaultBang": { "t": "ddg", "s": "DuckDuckGo", "u": "https://duckduckgo.com/?q={{{s}}}", "d": "duckduckgo.com" },
        "lastModified": last_modified,
    })
}

#[tokio::test]
async fn web_login_creates_the_user_and_a_cookie_session() {
    let app = TestApp::new().await;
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

    let users = app.collection("user").await;
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].get_str("externalId").unwrap(), GITHUB_ID.to_string());
    assert_eq!(users[0].get_str("displayName").unwrap(), "Octo Cat");
    assert!(
        app.collection("auth").await.is_empty(),
        "the login record is single-use"
    );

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

#[tokio::test]
async fn callback_rejects_a_state_that_does_not_match_the_cookie() {
    let app = TestApp::new().await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, _) = app.start_login("web").await;

    let response = app.callback(&auth_code, "forged").await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(app.collection("user").await.is_empty());
    assert_eq!(app.collection("auth").await.len(), 1);
}

#[tokio::test]
async fn callback_cannot_be_replayed() {
    let app = TestApp::new().await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, state) = app.start_login("web").await;

    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::FOUND);
    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn callback_rejects_a_login_older_than_ten_minutes() {
    let app = TestApp::new().await;
    app.mock_github(Some("Octo Cat")).await;
    let (auth_code, state) = app.start_login("web").await;
    let eleven_minutes_ago = bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() - 11 * 60 * 1000);
    app.state
        .auth()
        .update_one(
            doc! { "auth_code": &auth_code },
            doc! { "$set": { "createdAt": eleven_minutes_ago } },
        )
        .await
        .unwrap();

    assert_eq!(app.callback(&auth_code, &state).await.status, StatusCode::BAD_REQUEST);
    assert!(app.collection("user").await.is_empty());
}

#[tokio::test]
async fn ios_login_returns_both_tokens_and_rotates_through_the_body() {
    let app = TestApp::new().await;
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

#[tokio::test]
async fn login_matches_a_legacy_numeric_external_id_and_migrates_it() {
    let app = TestApp::new().await;
    let id = app
        .state
        .db
        .collection::<Document>("user")
        .insert_one(doc! { "provider": "github", "externalId": GITHUB_ID as f64, "displayName": "Old Name" })
        .await
        .unwrap()
        .inserted_id;

    app.login().await;

    let users = app.collection("user").await;
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].get("_id"), Some(&id));
    assert_eq!(users[0].get("externalId"), Some(&Bson::String(GITHUB_ID.to_string())));
    assert_eq!(users[0].get_str("displayName").unwrap(), "Octo Cat");
}

#[tokio::test]
async fn refresh_replay_revokes_the_session_and_logout_ends_it() {
    let app = TestApp::new().await;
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

#[tokio::test]
async fn concurrent_rotations_against_mongo_leave_no_valid_successor() {
    let app = TestApp::new().await;
    let instance_a = RefreshTokenService::new(MongoRefreshSessionStore::new(&app.state.db));
    let instance_b = RefreshTokenService::new(MongoRefreshSessionStore::new(&app.state.db));
    let token = instance_a.create("user-123").await.unwrap();

    let (first, second) = tokio::join!(instance_a.rotate(Some(&token)), instance_b.rotate(Some(&token)));
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(usize::from(first.is_some()) + usize::from(second.is_some()), 1);
    let successor = first.or(second).unwrap();
    assert_eq!(instance_a.rotate(Some(&successor.token)).await.unwrap(), None);
    let families = app.collection("refreshTokenFamily").await;
    assert!(families[0].get_datetime("revokedAt").is_ok());
}

#[tokio::test]
async fn protected_routes_reject_missing_or_invalid_tokens() {
    let app = TestApp::new().await;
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

#[tokio::test]
async fn settings_sync_creates_defaults_accepts_newer_and_rejects_older_versions() {
    let app = TestApp::new().await;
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
    assert_eq!(app.collection("settings").await.len(), 1);
}

#[tokio::test]
async fn settings_push_rejects_an_invalid_body_with_400() {
    let app = TestApp::new().await;
    let (token, _) = app.login().await;
    let mut invalid = settings("2099-01-01T00:00:00Z");
    invalid["customBangs"][0]["c"] = json!(false);
    assert_eq!(app.put_settings(&token, invalid).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        app.put_settings(&token, json!({ "customBangs": [] })).await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn settings_push_accepts_bodies_above_axums_default_limit() {
    let app = TestApp::new().await;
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

#[tokio::test]
async fn concurrent_pushes_keep_the_newest_version() {
    let app = TestApp::new().await;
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
    assert_eq!(app.collection("settings").await.len(), 1);
}

#[tokio::test]
async fn deleting_the_account_removes_all_data_and_is_idempotent() {
    let app = TestApp::new().await;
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
    for collection in ["user", "settings", "refreshTokenFamily", "refreshToken"] {
        assert!(
            app.collection(collection).await.is_empty(),
            "{collection} still has documents"
        );
    }
    assert_eq!(delete().await.status, StatusCode::NO_CONTENT);
    // The access token is still valid, but its user is gone.
    assert_eq!(
        app.get("/api/settings/v1.0", Some(&token)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn unknown_routes_and_methods_are_404_and_health_checks_mongo() {
    let app = TestApp::new().await;
    let missing = app.get("/nope", None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.text(), "Not Found");
    let wrong_method = app
        .send(request(Method::PATCH, "/api/settings/v1.0", None, Body::empty()))
        .await;
    assert_eq!(wrong_method.status, StatusCode::NOT_FOUND);
    assert_eq!(app.get("/healthz", None).await.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn cors_allows_only_the_frontend_origin_with_credentials() {
    let app = TestApp::new().await;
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
