//! `backend-rs`: reads the configuration, runs the start-up checks, migrates the schema
//! (Flyway-compatible history), and serves the API on `server.port` (4001 in every profile) until
//! SIGTERM or Ctrl-C.

use std::net::SocketAddr;
use std::process::ExitCode;

use backend_rs::config::Config;
use backend_rs::jwt::JwtKeys;
use backend_rs::{AppState, bugs, db, flyway, grpc, logging, routes, seed, telemetry};

#[tokio::main]
async fn main() -> ExitCode {
    // The image has no CMD. Older Compose files still pass JVM options (`-Xmx512m`); they mean
    // nothing here, so every argument is ignored.
    let _ignored: Vec<String> = std::env::args().skip(1).collect();
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Application run failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    logging::init(&config.logging);
    logging::install_panic_hook();
    let tracer = telemetry::init(&config.tracing);
    tracing::info!(
        "The following {} profile{} active: {}",
        config.profiles.len(),
        if config.profiles.len() == 1 {
            " is"
        } else {
            "s are"
        },
        config
            .profiles
            .iter()
            .map(|profile| format!("\"{profile}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Err(error) = config.check_startup() {
        tracing::error!("Application run failed: {error}");
        return ExitCode::FAILURE;
    }
    bugs::init(config.bug_mode);
    if config.bug_mode {
        tracing::warn!("Bug mode is ON: planted defects are active (training only)");
    }
    let jwt = match JwtKeys::from_config(&config.jwt) {
        Ok(jwt) => jwt,
        Err(error) => {
            tracing::error!("Application run failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    if config.flyway.enabled
        && let Err(error) = flyway::migrate(&config.datasource, &config.flyway).await
    {
        tracing::error!("Application run failed: {error}");
        return ExitCode::FAILURE;
    }
    let pool = db::pool(&config.datasource);
    if let Err(error) = seed::run(&config, &pool).await {
        tracing::error!("Application run failed: {error}");
        return ExitCode::FAILURE;
    }
    let port = config.server.port;
    let state = AppState::with_keys(config, pool, jwt);
    state.start_background_work().await;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let grpc_server = match grpc::start(&state, async move {
        let mut stopped = stopped;
        let _ = stopped.wait_for(|stop| *stop).await;
    })
    .await
    {
        Ok(server) => server,
        Err(error) => {
            tracing::error!("Application run failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("Cannot listen on port {port}: {error}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!("backend-rs started on port {port} (http)");
    let app = routes::router(&state).into_make_service_with_connect_info::<SocketAddr>();
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown().await;
            let _ = stop.send(true);
        })
        .await;
    if let Some(server) = grpc_server {
        if served.is_err() {
            server.abort();
        }
        let _ = server.await;
    }
    state.pool.close().await;
    if let Some(tracer) = tracer {
        let _ = tracer.shutdown();
    }
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("Server failed: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Resolves on SIGTERM (`docker stop`) or Ctrl-C; in-flight requests then finish.
async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("Commencing graceful shutdown. Waiting for active requests to complete");
}
