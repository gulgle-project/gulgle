//! A test server on a fresh Postgres database from `sqlx::test`, with GitHub
//! replaced by a wiremock server.
#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use gulgle_server::config::Config;
use gulgle_server::routes::router;
use gulgle_server::state::{AppState, SharedState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::matchers::{body_string_contains, header as header_is, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub const FRONTEND: &str = "http://localhost:5173";
pub const GITHUB_ID: u64 = 4242;
pub const JWT_KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

pub struct TestApp {
    pub app: Router,
    pub state: SharedState,
    pub github: MockServer,
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl TestResponse {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    pub fn location(&self) -> &str {
        self.headers[header::LOCATION].to_str().unwrap()
    }

    pub fn set_cookies(&self) -> Vec<&str> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect()
    }

    /// The value a `Set-Cookie` header assigns to `name`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.set_cookies().into_iter().find_map(|cookie| {
            let value = cookie.strip_prefix(&format!("{name}="))?;
            Some(value.split(';').next().unwrap().to_string())
        })
    }
}

impl TestApp {
    pub async fn new(db: PgPool) -> Self {
        let github = MockServer::start().await;
        let config = Config {
            listen_host: "127.0.0.1".into(),
            listen_port: 0,
            database_url: String::new(),
            mongo_import_url: None,
            base_url: "http://localhost:8080".into(),
            base_frontend_url: FRONTEND.into(),
            jwt_key: JWT_KEY.to_vec(),
            github_client_id: "client-id".into(),
            github_client_secret: "client-secret".into(),
            github_oauth_url: github.uri(),
            github_api_url: github.uri(),
            dev_env: true,
        };
        let state = AppState::new(config, db).unwrap();
        Self {
            app: router(state.clone()).unwrap(),
            state,
            github,
        }
    }

    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
        TestResponse { status, headers, body }
    }

    pub async fn get(&self, uri: &str, token: Option<&str>) -> TestResponse {
        self.send(request(Method::GET, uri, token, Body::empty())).await
    }

    pub async fn put_settings(&self, token: &str, settings: Value) -> TestResponse {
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

    pub async fn mock_github(&self, name: Option<&str>) {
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
    pub async fn start_login(&self, platform: &str) -> (String, String) {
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

    pub async fn callback(&self, auth_code: &str, state: &str) -> TestResponse {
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
    pub async fn login(&self) -> (String, String) {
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

    pub async fn refresh_with_cookie(&self, token: &str) -> TestResponse {
        let mut request = request(Method::POST, "/api/auth/refresh", None, Body::empty());
        request
            .headers_mut()
            .insert(header::COOKIE, format!("gulgle-refresh={token}").parse().unwrap());
        self.send(request).await
    }

    pub async fn count(&self, table: &str) -> i64 {
        // Table names come from the tests themselves.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.state.db)
            .await
            .unwrap()
    }
}

pub fn request(method: Method, uri: &str, token: Option<&str>, body: Body) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(body).unwrap()
}

pub fn settings(last_modified: &str) -> Value {
    json!({
        "customBangs": [{ "t": "gh", "s": "GitHub", "u": "https://github.com/search?q={{{s}}}", "d": "github.com", "c": true }],
        "defaultBang": { "t": "ddg", "s": "DuckDuckGo", "u": "https://duckduckgo.com/?q={{{s}}}", "d": "duckduckgo.com" },
        "lastModified": last_modified,
    })
}
