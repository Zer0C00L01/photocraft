use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use photocraft_art_server::{AppState, Config, FontRegistry, build_router};

#[tokio::main]
async fn main() {
    init_tracing();

    let config = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            error!(error = %err, "configuration error");
            std::process::exit(1);
        }
    };

    let bind_addr = config.bind_addr.clone();
    let fonts = Arc::new(FontRegistry::load(config.fonts_dir.as_deref()));
    let state = AppState::new(config, fonts);

    // Background idle-session TTL reaper.
    let reaper_sessions = Arc::clone(&state.sessions);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            let removed = reaper_sessions.evict_expired().await;
            if removed > 0 {
                info!(removed, "evicted expired art editing sessions");
            }
        }
    });

    let app = build_router(state);
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            error!(bind_addr = %bind_addr, error = %err, "failed to bind TCP listener");
            std::process::exit(1);
        }
    };

    info!(
        bind_addr = %bind_addr,
        version = env!("CARGO_PKG_VERSION"),
        "photocraft-art-server listening"
    );

    if let Err(err) = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await {
        error!(error = %err, "server exited with error");
        std::process::exit(1);
    }

    info!("photocraft-art-server shut down cleanly");
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("photocraft_art_server=info,tower_http=info"));
    let json_logs = std::env::var("ART_SERVER_LOG_JSON").ok().is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    if json_logs {
        tracing_subscriber::fmt().with_env_filter(filter).json().init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => { info!("received SIGINT, starting graceful shutdown"); }
        () = terminate => { info!("received SIGTERM, starting graceful shutdown"); }
    }
}
