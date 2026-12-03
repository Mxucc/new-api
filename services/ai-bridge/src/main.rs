mod admin;
mod auth;
mod auth_failure;
mod config;
mod forensic_writer;
mod logger;
mod observability;
mod private_file;
mod proxy;
mod rate_limit;
mod responses_chat;
mod sse_image;
mod structured_outputs;
mod tool_compat;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{Router, routing::any};
use tracing::{info, warn};

use crate::{config::Config, proxy::AppState};

const PROTOCOL_ROUTE_ROOTS: &[&str] = &[
    "/v1",
    "/v1beta",
    "/mj",
    "/suno",
    "/kling/v1",
    "/jimeng",
    "/pg",
];
const PROTOCOL_ROUTE_PATTERNS: &[&str] = &["/:mode/mj"];

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let observability = Arc::new(observability::Observability::new());
    observability::install_global(observability.clone());
    let log_guard = logger::init_tracing(&config)?;
    log_guard.keepalive_marker();

    let listen_addr = config.listen_addr;
    let upstream_base_url = config.upstream_base_url.clone();
    let reload_interval = config.config_reload_interval;
    let auto_restart_interval = config.auto_restart_interval;
    let shutdown_drain_timeout = config.shutdown_drain_timeout;
    let app_state = Arc::new(AppState::new_with_observability(config, observability)?);
    if let Some(interval) = reload_interval {
        spawn_config_reload_task(app_state.clone(), interval);
    }
    spawn_forensic_retention_task(app_state.clone());

    let app =
        admin::mount_routes(mount_protocol_routes(Router::new())).with_state(app_state.clone());

    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    info!(
        listen_addr = %listen_addr,
        upstream_base_url = %upstream_base_url,
        auto_restart_interval_secs = auto_restart_interval.map(|interval| interval.as_secs()),
        shutdown_drain_timeout_secs = shutdown_drain_timeout.map(|timeout| timeout.as_secs()),
        "ai-bridge proxy started"
    );

    serve_with_bounded_graceful_shutdown(
        listener,
        app,
        shutdown_signal(auto_restart_interval),
        shutdown_drain_timeout,
    )
    .await?;

    if !app_state
        .forensic_writer
        .flush_with_timeout(Duration::from_secs(5))
        .await
    {
        warn!(
            event = "forensic_writer_shutdown_flush_timeout",
            "timed out waiting for pending forensic records to flush during shutdown"
        );
    }

    Ok(())
}

const FORENSIC_RETENTION_CHECK_INTERVAL: Duration = Duration::from_secs(3_600);

fn spawn_forensic_retention_task(app_state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let config = app_state.config_snapshot();
            if let Some(retention) = config.forensic_retention {
                let bad_gateway_dir = config.bad_gateway_log_dir.clone();
                let service_unavailable_dir = config.service_unavailable_log_dir.clone();
                let now = std::time::SystemTime::now();
                let prune_result = tokio::task::spawn_blocking(move || {
                    let removed_502 = forensic_writer::prune_expired_forensic_logs(
                        &bad_gateway_dir,
                        retention,
                        now,
                    );
                    let removed_503 = if service_unavailable_dir != bad_gateway_dir {
                        forensic_writer::prune_expired_forensic_logs(
                            &service_unavailable_dir,
                            retention,
                            now,
                        )
                    } else {
                        0
                    };
                    removed_502 + removed_503
                })
                .await;

                match prune_result {
                    Ok(removed) if removed > 0 => {
                        info!(
                            event = "forensic_logs_pruned",
                            removed_files = removed,
                            retention_secs = retention.as_secs(),
                            "pruned expired forensic minute log files"
                        );
                    }
                    Ok(_) => {}
                    Err(join_error) => {
                        warn!(
                            event = "forensic_retention_task_panicked",
                            error = %join_error,
                            "forensic log retention task panicked"
                        );
                    }
                }
            }

            tokio::time::sleep(FORENSIC_RETENTION_CHECK_INTERVAL).await;
        }
    });
}

async fn serve_with_bounded_graceful_shutdown<F>(
    listener: tokio::net::TcpListener,
    app: Router,
    signal: F,
    shutdown_drain_timeout: Option<Duration>,
) -> std::io::Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let serve = std::future::IntoFuture::into_future(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            signal.await;
            let _ = shutdown_tx.send(true);
        }),
    );
    tokio::pin!(serve);

    let drain_deadline = async {
        match shutdown_drain_timeout {
            Some(timeout) => {
                while !*shutdown_rx.borrow_and_update() {
                    if shutdown_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                tokio::time::sleep(timeout).await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(drain_deadline);

    tokio::select! {
        result = &mut serve => result,
        () = &mut drain_deadline => {
            warn!(
                event = "graceful_shutdown_drain_timeout",
                drain_timeout_secs = shutdown_drain_timeout.map(|timeout| timeout.as_secs()),
                "graceful shutdown drain timed out with open connections; exiting for supervisor restart"
            );
            Ok(())
        }
    }
}

fn spawn_config_reload_task(app_state: Arc<AppState>, interval: Duration) {
    tokio::spawn(async move {
        let mut interval = interval;

        loop {
            tokio::time::sleep(interval).await;

            let app_state_clone = app_state.clone();
            match tokio::task::spawn_blocking(move || reload_runtime_config(&app_state_clone)).await
            {
                Ok(Ok(Some(next_interval))) => {
                    app_state.observability.record_reload(true, "automatic");
                    interval = next_interval;
                }
                Ok(Ok(None)) => {
                    app_state.observability.record_reload(true, "automatic");
                    info!(
                        event = "config_reload_disabled",
                        "runtime configuration reload disabled by current configuration"
                    );
                    break;
                }
                Ok(Err(error)) => {
                    app_state.observability.record_reload(false, "automatic");
                    warn!(
                        event = "config_reload_failed",
                        error = %error,
                        "failed to reload runtime configuration; keeping previous config"
                    );
                }
                Err(join_error) => {
                    app_state.observability.record_reload(false, "automatic");
                    warn!(
                        event = "config_reload_task_panicked",
                        error = %join_error,
                        "config reload blocking task panicked; keeping previous config"
                    );
                }
            }
        }
    });
}

fn reload_runtime_config(app_state: &AppState) -> Result<Option<Duration>> {
    let config = Config::from_env()?;
    let upstream_base_url = config.upstream_base_url.clone();
    let reload_interval = config.config_reload_interval;
    let reload_interval_secs = reload_interval.map(|interval| interval.as_secs());
    let stream_event_stall_retry_enabled = config.stream_event_stall_retry_enabled;
    let stream_event_stall_timeout_secs = config
        .stream_event_stall_timeout
        .map(|timeout| timeout.as_secs());
    let upstream_502_cooldown_enabled = config.upstream_502_cooldown_enabled;
    let upstream_error_cooldown_enabled = config.upstream_error_cooldown_enabled;
    let cyber_policy_confirmation_rules_file = config
        .cyber_policy_confirmation_rules_file
        .as_ref()
        .map(|path| path.display().to_string());

    app_state.reload_runtime(config)?;

    info!(
        event = "config_reloaded",
        upstream_base_url = %upstream_base_url,
        reload_interval_secs,
        stream_event_stall_retry_enabled,
        stream_event_stall_timeout_secs,
        upstream_502_cooldown_enabled,
        upstream_error_cooldown_enabled,
        cyber_policy_confirmation_rules_file,
        "runtime configuration reloaded"
    );

    Ok(reload_interval)
}

fn mount_protocol_routes(mut router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    for root in PROTOCOL_ROUTE_ROOTS {
        router = mount_protocol_route(router, root);
    }
    for pattern in PROTOCOL_ROUTE_PATTERNS {
        router = mount_protocol_route(router, pattern);
    }
    router
}

fn mount_protocol_route(router: Router<Arc<AppState>>, route: &str) -> Router<Arc<AppState>> {
    let wildcard = format!("{route}/*path");
    router
        .route(route, any(proxy::handle_protocol))
        .route(&wildcard, any(proxy::handle_protocol))
}

async fn shutdown_signal(auto_restart_interval: Option<Duration>) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let auto_restart = async move {
        match auto_restart_interval {
            Some(interval) => tokio::time::sleep(interval).await,
            None => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        _ = ctrl_c => {
            info!(event = "shutdown_signal", signal = "ctrl_c", "shutdown signal received");
        },
        _ = terminate => {
            info!(event = "shutdown_signal", signal = "sigterm", "shutdown signal received");
        },
        _ = auto_restart => {
            info!(
                event = "auto_restart_due",
                auto_restart_interval_secs = auto_restart_interval.map(|interval| interval.as_secs()),
                "auto-restart interval reached; shutting down for supervisor restart"
            );
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_route_roots_cover_model_protocols_without_admin_api() {
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/v1"));
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/v1beta"));
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/mj"));
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/suno"));
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/kling/v1"));
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/jimeng"));
        assert!(PROTOCOL_ROUTE_ROOTS.contains(&"/pg"));
        assert!(PROTOCOL_ROUTE_PATTERNS.contains(&"/:mode/mj"));
        assert!(!PROTOCOL_ROUTE_ROOTS.contains(&"/api"));
        assert!(!PROTOCOL_ROUTE_PATTERNS.contains(&"/api"));
    }

    #[test]
    fn protocol_routes_can_be_mounted() {
        let _router = mount_protocol_routes(Router::<Arc<AppState>>::new());
    }

    #[test]
    fn admin_routes_can_be_mounted_with_protocol_routes() {
        let _router = admin::mount_routes(mount_protocol_routes(Router::<Arc<AppState>>::new()));
    }

    #[tokio::test]
    async fn bounded_graceful_shutdown_exits_even_when_stream_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
        let connected_tx = Arc::new(std::sync::Mutex::new(Some(connected_tx)));

        let app = Router::new()
            .route(
                "/healthz",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
            )
            .route(
                "/stall",
                axum::routing::get({
                    let connected_tx = connected_tx.clone();
                    move || {
                        let connected_tx = connected_tx.clone();
                        async move {
                            if let Some(tx) = connected_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            let stream = async_stream::stream! {
                                yield Ok::<_, std::convert::Infallible>(bytes::Bytes::from_static(b"data: first\n\n"));
                                std::future::pending::<()>().await;
                            };
                            axum::body::Body::from_stream(stream)
                        }
                    }
                }),
            );

        let (trigger_tx, trigger_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            serve_with_bounded_graceful_shutdown(
                listener,
                app,
                async move {
                    let _ = trigger_rx.await;
                },
                Some(Duration::from_millis(80)),
            )
            .await
        });

        let client = reqwest::Client::new();
        let health = client
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), axum::http::StatusCode::OK);

        let _stalled_resp = client
            .get(format!("http://{addr}/stall"))
            .send()
            .await
            .unwrap();
        connected_rx.await.unwrap();

        let _ = trigger_tx.send(());
        let exited = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server must exit within drain timeout even with stalled stream")
            .unwrap();
        assert!(exited.is_ok());
    }
}
