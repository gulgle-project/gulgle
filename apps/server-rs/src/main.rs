use std::io::IsTerminal;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::Context;
use gulgle_server::config::Config;
use gulgle_server::import::import_from_mongo;
use gulgle_server::routes::router;
use gulgle_server::state::{AppState, SharedState};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tracing_subscriber::EnvFilter;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        // No colour codes in container logs.
        .with_ansi(std::io::stdout().is_terminal())
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,gulgle_server=debug")),
        )
        .init();

    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck().await;
    }

    tracing::info!("Creating server...");
    let config = Config::from_env()?;
    let address = (config.listen_host.clone(), config.listen_port);
    let import_url = config.mongo_import_url.clone();
    let state = AppState::connect(config).await?;
    if let Some(url) = import_url {
        import_from_mongo(&state.db, &url)
            .await
            .context("importing from MongoDB")?;
    }
    tokio::spawn(delete_expired_regularly(state.clone()));
    let app = router(state)?;

    let listener = TcpListener::bind(&address)
        .await
        .with_context(|| format!("binding {}:{}", address.0, address.1))?;
    tracing::info!("Server created, listening on {}:{}", address.0, address.1);

    let shutdown_requested = std::sync::Arc::new(Notify::new());
    let notify = shutdown_requested.clone();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown_signal().await;
        tracing::info!("Shutting down...");
        notify.notify_one();
    });

    tokio::select! {
        result = server => result?,
        () = async {
            shutdown_requested.notified().await;
            tokio::time::sleep(SHUTDOWN_TIMEOUT).await;
        } => tracing::warn!("Graceful shutdown timed out; closing active connections"),
    }
    Ok(())
}

async fn delete_expired_regularly(state: SharedState) {
    let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
    loop {
        interval.tick().await;
        if let Err(error) = state.delete_expired().await {
            tracing::error!("Deleting expired logins and sessions failed: {error}");
        }
    }
}

async fn shutdown_signal() {
    let mut terminate = signal(SignalKind::terminate()).expect("installing the SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// `gulgle-server healthcheck`: for container health checks, since the
/// runtime image has no curl. Exits non-zero unless `/healthz` succeeds.
async fn healthcheck() -> anyhow::Result<()> {
    let _ = dotenvy::from_filename(".env.local");
    let _ = dotenvy::from_filename(".env");
    let port = std::env::var("LISTEN_PORT").context("LISTEN_PORT is not set")?;
    let host = probe_host(&std::env::var("LISTEN_HOST").unwrap_or_default());
    reqwest::Client::new()
        .get(format!("http://{host}:{port}/healthz"))
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Where the server listening on `listen_host` can be reached from inside
/// its container: loopback for wildcard addresses, otherwise the address itself.
fn probe_host(listen_host: &str) -> String {
    match listen_host.parse::<IpAddr>() {
        Ok(ip) if ip.is_unspecified() && ip.is_ipv6() => "[::1]".into(),
        Ok(ip) if ip.is_unspecified() => "127.0.0.1".into(),
        Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
        Ok(IpAddr::V4(ip)) => ip.to_string(),
        Err(_) if listen_host.is_empty() => "127.0.0.1".into(),
        Err(_) => listen_host.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::probe_host;

    #[test]
    fn probes_the_address_the_server_listens_on() {
        assert_eq!(probe_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(probe_host("::"), "[::1]");
        assert_eq!(probe_host("::1"), "[::1]");
        assert_eq!(probe_host("10.0.0.5"), "10.0.0.5");
        assert_eq!(probe_host("localhost"), "localhost");
    }
}
