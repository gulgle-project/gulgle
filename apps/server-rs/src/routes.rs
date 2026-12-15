use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::auth::{self, github};
use crate::db;
use crate::error::not_found;
use crate::state::SharedState;
use crate::{settings, user};

const SETTINGS_BODY_LIMIT: usize = 16 * 1024 * 1024;

pub fn router(state: SharedState) -> anyhow::Result<Router> {
    let frontend_origin = reqwest::Url::parse(&state.config.base_frontend_url)?
        .origin()
        .ascii_serialization();
    let cors = CorsLayer::new()
        // Echo the origin only when it matches, like Hono's `cors`, rather than
        // always sending the frontend origin.
        .allow_origin(AllowOrigin::predicate(move |origin: &HeaderValue, _| {
            origin.as_bytes() == frontend_origin.as_bytes()
        }))
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS])
        .allow_headers([CONTENT_TYPE, AUTHORIZATION])
        .allow_credentials(true);

    Ok(Router::new()
        .route("/api/auth/github", get(github::login))
        .route("/api/auth/github/callback", get(github::callback))
        .route("/api/auth/refresh", post(auth::refresh))
        .route("/api/auth/logout", post(auth::logout))
        .route(
            "/api/user/v1.0/current",
            get(user::get_current).delete(user::delete_current),
        )
        .route(
            "/api/settings/v1.0",
            get(settings::pull)
                .put(settings::push)
                // Node accepted any size; MongoDB caps a document at 16 MiB.
                .layer(DefaultBodyLimit::max(SETTINGS_BODY_LIMIT)),
        )
        .route("/healthz", get(health))
        // Like the Node server, an unsupported method is a plain 404.
        .fallback(async || not_found())
        .method_not_allowed_fallback(async || not_found())
        .layer(cors)
        .layer(CatchPanicLayer::custom(|_| {
            tracing::error!("Request handler panicked");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }))
        .layer(middleware::from_fn(log_request))
        .with_state(state))
}

async fn log_request(request: Request, next: Next) -> Response {
    tracing::info!("{} {}", request.method(), request.uri().path());
    next.run(request).await
}

async fn health(State(state): State<SharedState>) -> StatusCode {
    match db::ping(&state.db).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(error) => {
            tracing::error!("Health check failed: {error}");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
