use anyhow::{Context, bail};
use axum::extract::{Query, State};
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{AppendHeaders, IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bson::oid::ObjectId;
use bson::{Bson, DateTime, doc};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Url;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::cookies::{AUTH_CODE_COOKIE, CookieJar, get_cookie};
use super::jwt;
use crate::models::{AuthEntity, PROVIDER_GITHUB, Platform, User};
use crate::state::{AUTH_TTL, SharedState};

const GITHUB_API_VERSION: &str = "2026-03-10";

/// The characters JavaScript's `encodeURIComponent` escapes.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

#[derive(Deserialize)]
pub struct LoginQuery {
    platform: Option<String>,
}

pub async fn login(State(state): State<SharedState>, Query(query): Query<LoginQuery>, headers: HeaderMap) -> Response {
    match start_login(&state, query).await {
        Ok((location, auth_code)) => {
            let jar = CookieJar::new(state.config.dev_env, &headers);
            (
                StatusCode::FOUND,
                [(LOCATION, location), (SET_COOKIE, jar.auth_code(&auth_code))],
            )
                .into_response()
        }
        Err(error) => {
            tracing::error!("GitHub login error: {error:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Login failed").into_response()
        }
    }
}

async fn start_login(state: &SharedState, query: LoginQuery) -> anyhow::Result<(String, String)> {
    let platform = match query.platform.as_deref() {
        Some("ios") => Platform::Ios,
        _ => Platform::Web,
    };
    let mut verifier = [0u8; 32];
    rand::fill(&mut verifier);
    let code_verifier = URL_SAFE_NO_PAD.encode(verifier);
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
    let auth = AuthEntity {
        provider: PROVIDER_GITHUB.into(),
        code_verifier,
        auth_code: uuid::Uuid::new_v4().to_string(),
        platform,
        created_at: DateTime::now(),
    };
    state.auth().insert_one(&auth).await?;

    let config = &state.config;
    let mut url = Url::parse(&format!("{}/login/oauth/authorize", config.github_oauth_url))?;
    url.query_pairs_mut()
        .append_pair("client_id", &config.github_client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_url(state))
        .append_pair("scope", "user")
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256")
        // The auth code is unguessable and also sits in the HttpOnly cookie,
        // so it doubles as the state value that binds the callback to it.
        .append_pair("state", &auth.auth_code);
    Ok((url.into(), auth.auth_code))
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

pub async fn callback(
    State(state): State<SharedState>,
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
) -> Response {
    let rejected = |reason: &str| {
        tracing::warn!("GitHub callback rejected: {reason}");
        (StatusCode::BAD_REQUEST, "Login failed").into_response()
    };

    let Some(auth_code) = get_cookie(&headers, AUTH_CODE_COOKIE) else {
        return rejected("missing auth code cookie");
    };
    if !query
        .state
        .as_deref()
        .is_some_and(|value| constant_time_eq(value.as_bytes(), auth_code.as_bytes()))
    {
        return rejected("state does not match the auth code cookie");
    }
    let Some(code) = query.code else {
        return rejected("missing OAuth code parameter");
    };
    // Deleting on lookup makes every login flow single-use. The TTL index only
    // removes expired logins eventually, so the cutoff is checked here too.
    let cutoff = DateTime::from_millis(DateTime::now().timestamp_millis() - AUTH_TTL.as_millis() as i64);
    let auth = match state
        .auth()
        .find_one_and_delete(doc! { "auth_code": auth_code, "createdAt": { "$gte": cutoff } })
        .await
    {
        Ok(Some(auth)) => auth,
        Ok(None) => return rejected("unknown, expired or already used auth code"),
        Err(error) => return failed(error.into()),
    };

    match finish_login(&state, &code, &auth).await {
        Ok((user_id, platform)) => match issue_session(&state, &user_id, platform, &headers).await {
            Ok(response) => response,
            Err(error) => failed(error),
        },
        Err(error) => failed(error),
    }
}

fn failed(error: anyhow::Error) -> Response {
    tracing::error!("GitHub callback error: {error:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "Login failed").into_response()
}

async fn finish_login(state: &SharedState, code: &str, auth: &AuthEntity) -> anyhow::Result<(String, Platform)> {
    if auth.provider != PROVIDER_GITHUB {
        bail!("OAuth Error invalid provider: {}", auth.provider);
    }

    tracing::info!("Exchanging code for tokens...");
    let access_token = exchange_code(state, code, &auth.code_verifier).await?;
    tracing::info!("Getting user external id...");
    let github_user = fetch_github_user(state, &access_token).await?;
    let external_id = github_user.id.to_string();
    let display_name = github_user.name.filter(|name| !name.is_empty());
    let email = github_user.email.filter(|email| !email.is_empty());

    let mut external_ids = vec![Bson::String(external_id.clone())];
    if let Ok(legacy) = external_id.parse::<i64>() {
        external_ids.push(Bson::Int64(legacy));
    }
    let users = state.users();
    let existing = users
        .find_one(doc! { "provider": PROVIDER_GITHUB, "externalId": { "$in": external_ids } })
        .await?;

    let id = match existing {
        None => {
            tracing::info!("Creating new user...");
            let user = User {
                id: None,
                provider: PROVIDER_GITHUB.into(),
                external_id: Bson::String(external_id),
                display_name,
                email,
            };
            users
                .insert_one(&user)
                .await?
                .inserted_id
                .as_object_id()
                .context("inserted user has no ObjectId")?
        }
        Some(user) => {
            tracing::info!("User found, using existing ID");
            let id: ObjectId = user.id.context("User found without ID")?;
            // Update if out of date; also moves legacy numeric ids to strings.
            users
                .update_one(
                    doc! { "_id": id },
                    doc! { "$set": {
                        "externalId": external_id,
                        "displayName": display_name,
                        "email": email,
                    } },
                )
                .await?;
            id
        }
    };
    Ok((id.to_hex(), auth.platform))
}

async fn exchange_code(state: &SharedState, code: &str, code_verifier: &str) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        error: Option<String>,
    }

    let config = &state.config;
    let response: TokenResponse = state
        .http
        .post(format!("{}/login/oauth/access_token", config.github_oauth_url))
        .header("Accept", "application/json")
        .form(&[
            ("client_id", config.github_client_id.as_str()),
            ("client_secret", config.github_client_secret.as_str()),
            ("code", code),
            ("code_verifier", code_verifier),
            ("redirect_uri", &redirect_url(state)),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    // GitHub reports errors such as bad_verification_code with a 200.
    response
        .access_token
        .with_context(|| format!("No access token received from OAuth provider: {:?}", response.error))
}

#[derive(Deserialize)]
struct GitHubUser {
    id: u64,
    name: Option<String>,
    email: Option<String>,
}

async fn fetch_github_user(state: &SharedState, access_token: &str) -> anyhow::Result<GitHubUser> {
    state
        .http
        .get(format!("{}/user", state.config.github_api_url))
        .bearer_auth(access_token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("Could not retrieve user external id")
}

async fn issue_session(
    state: &SharedState,
    user_id: &str,
    platform: Platform,
    headers: &HeaderMap,
) -> anyhow::Result<Response> {
    let token = jwt::create_token(&state.config.jwt_key, user_id)?;
    let refresh_token = state.refresh_tokens.create(user_id).await?;
    let location = match platform {
        Platform::Ios => format!(
            "gulgle://auth/callback#token={}&refresh_token={}",
            utf8_percent_encode(&token, URI_COMPONENT),
            utf8_percent_encode(&refresh_token, URI_COMPONENT)
        ),
        Platform::Web => format!("{}/#/auth/success", state.config.base_frontend_url),
    };
    tracing::debug!("Redirecting authenticated {platform:?} client");

    let jar = CookieJar::new(state.config.dev_env, headers);
    Ok((
        StatusCode::FOUND,
        // Two Set-Cookie headers: a plain header array would keep only the last.
        AppendHeaders([
            (LOCATION, location),
            (SET_COOKIE, jar.clear_auth_code()),
            (SET_COOKIE, jar.refresh(&refresh_token)),
        ]),
    )
        .into_response())
}

fn redirect_url(state: &SharedState) -> String {
    format!("{}/api/auth/github/callback", state.config.base_url)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}
