//! Headless background agent (`omnish agent`).
//!
//! Connects to the daemon as a per-user host agent, registers with
//! `HostHello`, and syncs the plugin bundle. It never touches a PTY,
//! raw mode, or terminal UI.
//!
//! Subcommands `install/enable/disable/status/uninstall` manage the
//! per-user OS service (systemd user unit or macOS LaunchAgent).

use crate::agent_service;
use crate::panic_hook;
use anyhow::{Context, Result};
use fs2::FileExt;
use omnish_common::config::{load_client_config, omnish_dir, ClientConfig};
use omnish_protocol::message::*;
use omnish_transport::rpc_client::RpcClient;
use std::sync::Arc;
use std::time::Duration;

const HEARTBEAT_INTERVAL_SECS: u64 = 30;
const HEARTBEAT_TIMEOUT_SECS: u64 = 10;
const PLUGIN_SYNC_INTERVAL_SECS: u64 = 300;
/// First daemon protocol version that understands `HostHello`.
const MIN_AGENT_PROTOCOL_VERSION: u32 = 27;

const USAGE: &str = "Usage: omnish agent [install|enable|disable|status|uninstall]

Without a subcommand, runs the headless agent in the foreground.";

pub async fn run_cli(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None | Some("run") => run_agent().await,
        Some("install") => finish(agent_service::install()),
        Some("enable") => finish(agent_service::enable()),
        Some("disable") => finish(agent_service::disable()),
        Some("uninstall") => finish(agent_service::uninstall()),
        Some("status") => finish(agent_service::status()),
        Some("help") | Some("-h") | Some("--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown agent subcommand '{}'\n{}", other, USAGE),
    }
}

fn finish(result: Result<String>) -> Result<()> {
    println!("{}", result?);
    Ok(())
}

async fn run_agent() -> Result<()> {
    init_agent_logging()?;

    // Single instance per user. Keep the file handle alive for the process lifetime.
    let _lock = match acquire_instance_lock()? {
        Some(file) => file,
        None => {
            tracing::warn!("another omnish agent is already running for this user; exiting");
            return Ok(());
        }
    };

    let config = load_client_config().unwrap_or_default();
    let hostname = current_hostname();
    let hello = host_hello(&config, &hostname);
    let daemon_addr = std::env::var("OMNISH_SOCKET")
        .unwrap_or_else(|_| config.daemon_addr.clone());
    let token_path = omnish_common::auth::default_token_path();
    let token = omnish_common::auth::load_token(&token_path)
        .with_context(|| format!("load auth token from {}", token_path.display()))?;

    let plugin_sync_notify = Arc::new(tokio::sync::Notify::new());
    let rpc = connect_agent(
        &daemon_addr,
        token,
        hello.clone(),
        plugin_sync_notify.clone(),
    )
    .await
    .with_context(|| format!("connect headless agent to {}", daemon_addr))?;

    tracing::info!(
        "omnish agent started: user={} host={} daemon={}",
        hello.user,
        hello.hostname,
        daemon_addr
    );

    tokio::spawn(plugin_sync_loop(
        rpc.clone(),
        hostname,
        plugin_sync_notify,
    ));

    let mut heartbeat = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The initial HostHello happens in the reconnect callback.
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                heartbeat_once(&rpc, &hello).await;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                // Drain pushes so the daemon's push writer never blocks, but
                // ignore messages that target interactive clients.
                while let Some(msg) = rpc.try_recv_push().await {
                    tracing::debug!(
                        "agent ignoring pushed message: {:?}",
                        std::mem::discriminant(&msg)
                    );
                }
            }
        }
    }
}

async fn heartbeat_once(rpc: &RpcClient, hello: &HostHello) {
    heartbeat_once_with_timeout(
        rpc,
        hello,
        Duration::from_secs(HEARTBEAT_TIMEOUT_SECS),
    )
    .await;
}

async fn heartbeat_once_with_timeout(rpc: &RpcClient, hello: &HostHello, timeout: Duration) {
    match tokio::time::timeout(timeout, rpc.call(Message::HostHello(hello.clone()))).await {
        Ok(Ok(Message::Ack)) => {}
        Ok(Ok(other)) => tracing::debug!(
            "agent heartbeat: unexpected reply {:?}",
            std::mem::discriminant(&other)
        ),
        Ok(Err(e)) => tracing::debug!("agent heartbeat failed: {:#}", e),
        Err(_) => {
            tracing::warn!(
                "agent heartbeat: no Ack within {}s, forcing reconnect",
                timeout.as_secs()
            );
            rpc.force_disconnect().await;
        }
    }
}

async fn plugin_sync_loop(
    rpc: RpcClient,
    hostname: String,
    notify: Arc<tokio::sync::Notify>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(PLUGIN_SYNC_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = notify.notified() => {}
        }
        // Network I/O inside sync_plugin_bundle is bounded by
        // PLUGIN_SYNC_IO_TIMEOUT; extraction/cleanup runs to completion here
        // and is awaited before the next sync can start, so two syncs never
        // touch the plugins directory concurrently.
        match crate::sync_plugin_bundle(&rpc, &hostname).await {
            Ok(()) => tracing::debug!("agent plugin sync completed"),
            Err(e) => tracing::warn!("agent plugin sync failed: {:#}", e),
        }
    }
}

fn init_agent_logging() -> Result<()> {
    let log_dir = omnish_dir().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join("agent.log");
    panic_hook::set_log_file(log_path.clone());

    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = tracing_subscriber::EnvFilter::new("debug");
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false);
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(layer)
            .try_init();
    }
    panic_hook::install();
    Ok(())
}

fn acquire_instance_lock() -> Result<Option<std::fs::File>> {
    let dir = omnish_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("agent.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open agent lock {}", path.display()))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(_) => Ok(None),
    }
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn current_hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|h| h.into_string().ok())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "localhost".to_string())
}

fn os_version() -> String {
    std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn host_hello(config: &ClientConfig, hostname: &str) -> HostHello {
    HostHello {
        user: current_user(),
        hostname: hostname.to_string(),
        client_addr: config.client_addr.clone(),
        platform: std::env::consts::OS.to_string(),
        os_version: os_version(),
        version: omnish_common::VERSION.to_string(),
        // Reserved for future capability negotiation; empty for now.
        capabilities: Vec::new(),
    }
}

async fn connect_agent(
    daemon_addr: &str,
    token: String,
    hello: HostHello,
    plugin_sync_notify: Arc<tokio::sync::Notify>,
) -> Result<RpcClient> {
    let tls_connector = if daemon_addr.contains(':') {
        let tls_dir = omnish_transport::tls::default_tls_dir();
        let cert_path = tls_dir.join("cert.pem");
        Some(omnish_transport::tls::make_connector(&cert_path)
            .map_err(|e| anyhow::anyhow!("set up TLS: {e}"))?)
    } else {
        None
    };

    RpcClient::connect_with_reconnect_full(
        daemon_addr,
        tls_connector,
        move |rpc| {
            let token = token.clone();
            let hello = hello.clone();
            let plugin_sync_notify = plugin_sync_notify.clone();
            let rpc = rpc.clone();
            Box::pin(async move {
                let auth = crate::call_bounded(&rpc, Message::Auth(Auth {
                    token,
                    protocol_version: PROTOCOL_VERSION,
                }))
                .await
                .context("agent auth")?;
                match auth {
                    Message::AuthResult(r) if r.ok => {
                        if r.protocol_version < MIN_AGENT_PROTOCOL_VERSION {
                            anyhow::bail!(
                                "daemon protocol {} is too old for host agent (need {})",
                                r.protocol_version,
                                MIN_AGENT_PROTOCOL_VERSION
                            );
                        }
                        tracing::debug!(
                            "agent auth ok: daemon_version={} protocol={}",
                            r.daemon_version,
                            r.protocol_version
                        );
                    }
                    Message::AuthResult(r) => {
                        anyhow::bail!(
                            "agent auth rejected (daemon_version={}, protocol={})",
                            r.daemon_version,
                            r.protocol_version
                        );
                    }
                    other => anyhow::bail!(
                        "unexpected auth reply: {:?}",
                        std::mem::discriminant(&other)
                    ),
                }

                let reply = crate::call_bounded(&rpc, Message::HostHello(hello.clone()))
                    .await
                    .context("send HostHello")?;
                match reply {
                    Message::Ack => {}
                    other => anyhow::bail!(
                        "unexpected HostHello reply: {:?}",
                        std::mem::discriminant(&other)
                    ),
                }

                // Trigger the dedicated sync task without blocking the
                // reconnect/registration callback on network I/O.
                plugin_sync_notify.notify_one();
                Ok(())
            })
        },
        Some(|| tracing::info!("agent reconnected to daemon")),
        Some(|| tracing::info!("agent disconnected from daemon")),
        Some(|msg: &str| tracing::warn!("agent reconnect: {}", msg)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_hello_carries_identity_and_capability() {
        let config = ClientConfig {
            client_addr: Some("huan@box".to_string()),
            ..Default::default()
        };
        let hello = host_hello(&config, "box.local");
        assert_eq!(hello.hostname, "box.local");
        assert_eq!(hello.client_addr.as_deref(), Some("huan@box"));
        assert!(!hello.user.is_empty());
        assert_eq!(hello.platform, std::env::consts::OS);
        assert!(hello.capabilities.is_empty());
    }

    #[test]
    fn usage_lists_service_subcommands() {
        for sub in ["install", "enable", "disable", "status", "uninstall"] {
            assert!(USAGE.contains(sub));
        }
    }

    #[tokio::test]
    async fn heartbeat_timeout_forces_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("agent-test.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // A peer that accepts the connection and reads nothing, never sends
        // an Ack (models a silently dead TCP path).
        let accept = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let rpc = RpcClient::connect_unix(sock.to_str().unwrap())
            .await
            .unwrap();
        let hello = host_hello(&ClientConfig::default(), "box");
        let start = std::time::Instant::now();
        heartbeat_once_with_timeout(&rpc, &hello, Duration::from_millis(100)).await;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!rpc.is_connected().await);
        accept.abort();
    }
}
