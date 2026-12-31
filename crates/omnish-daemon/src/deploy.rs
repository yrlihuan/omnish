//! Client deployment via the bundled `deploy.sh` script.
//!
//! Spawns `bash $OMNISH_DIR/deploy.sh <user@host>` in the background and
//! pushes a NoticePush back to all connected clients reporting the result.

use crate::update_cache::UpdateCache;
use omnish_common::config::{DaemonConfig, ProxyConfig};
use omnish_protocol::message::{Message, NoticeLevel};
use omnish_transport::rpc_server::PushRegistry;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// Upper bound on a deploy run. scp of the binaries over a slow link can take
/// tens of seconds; 2 minutes leaves headroom without letting a stuck task leak.
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(120);

/// Max stderr lines to surface in the failure notice.
const STDERR_LINE_LIMIT: usize = 5;

/// Marker line deploy.sh emits on stderr to signal a partial-success condition.
/// Format: `OMNISH_DEPLOY_STATUS: <kind> <target> [platform]`.
const STATUS_MARKER: &str = "OMNISH_DEPLOY_STATUS:";

/// Outcome of a single `deploy.sh` run.
enum DeployOutcome {
    /// Binaries copied and client.toml written (or already present, or no addr
    /// configured). Nothing for the user to do.
    Ok,
    /// Binaries copied but the remote could not reach any daemon candidate, so
    /// no client.toml was written.
    ProbeFailed,
    /// Binaries copied but daemon uses a Unix socket; a remote client cannot
    /// use it, so no client.toml was written.
    UnixSocket,
    /// The script detected a supported platform with no usable local archive.
    NoPackage(String),
    /// Deploy itself failed (scp error, missing script, ssh failure, etc.).
    Failed(String),
}

/// Validate an ssh target. Accepts either `host` (user defaults come from the
/// caller's ssh config / $USER) or `user@host`. Rejects empty segments and
/// shell metacharacters so the string is safe to pass as a single argv word.
pub fn parse_target(target: &str) -> Option<String> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let bad = |s: &str| s.chars().any(|c| {
        c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '$' | '\\' | ';' | '|' | '&' | '<' | '>' | '(' | ')')
    });
    match target.split_once('@') {
        Some((user, host)) => {
            if user.is_empty() || host.is_empty() { return None; }
            if bad(user) || bad(host) { return None; }
        }
        None => {
            if bad(target) { return None; }
        }
    }
    Some(target.to_string())
}

/// Spawn `deploy.sh` for the given target. Returns immediately; the result is
/// delivered as a NoticePush broadcast through `push_registry` when the
/// script exits.
///
/// `config` supplies the update source, proxy and listen address (forwarded to
/// deploy.sh as `OMNISH_DAEMON_ADDR`). The script uses it to generate a
/// minimal `client.toml` on first deploy when the remote has none.
/// `kind` tags the resulting NoticePush so only the initiating client
/// displays it (e.g. "add_client" or "deploy_client"). Pass a static str
/// matching the handler name the client side `expect()`ed.
pub fn spawn_deploy(
    omnish_dir: PathBuf,
    target: String,
    config: &DaemonConfig,
    cache: Arc<UpdateCache>,
    push_registry: PushRegistry,
    kind: &'static str,
) {
    let listen_addr = config.listen_addr.clone();
    let source = config.tasks.get("auto_update").and_then(|task| task.get_opt_string("check_url"));
    let proxy = config.proxy.clone();
    tokio::spawn(async move {
        let outcome = match tokio::time::timeout(
            DEPLOY_TIMEOUT,
            deploy_with_cache(&omnish_dir, &target, &listen_addr, &cache, source.as_deref(), &proxy),
        ).await {
            Ok(inner) => inner,
            Err(_) => DeployOutcome::Failed(format!("timed out after {}s", DEPLOY_TIMEOUT.as_secs())),
        };
        let (level, text) = match outcome {
            DeployOutcome::Ok => (NoticeLevel::Info, format!("Deployed to {}", target)),
            DeployOutcome::ProbeFailed => (
                NoticeLevel::Info,
                format!(
                    "Deployed to {}, but could not reach daemon from remote. \
                     Edit ~/.omnish/client.toml on {} and set daemon_addr manually",
                    target, target,
                ),
            ),
            DeployOutcome::UnixSocket => (
                NoticeLevel::Info,
                format!(
                    "Deployed to {}, but daemon uses a Unix socket. \
                     Configure daemon_addr manually",
                    target,
                ),
            ),
            DeployOutcome::NoPackage(platform) => (
                NoticeLevel::Error,
                format!("Deploy to {target} failed: no usable package for {platform} after fetching"),
            ),
            DeployOutcome::Failed(err) => (
                NoticeLevel::Error,
                format!("Deploy to {} failed: {}", target, err),
            ),
        };
        broadcast_notice(&push_registry, level, text, kind).await;
    });
}

/// Only retry a cache miss, which occurs before any remote changes.
async fn deploy_with_cache(
    dir: &Path,
    target: &str,
    listen_addr: &str,
    cache: &UpdateCache,
    source: Option<&str>,
    proxy: &ProxyConfig,
) -> DeployOutcome {
    let platform = match run_deploy(dir, target, listen_addr).await {
        DeployOutcome::NoPackage(platform) => platform,
        other => return other,
    };
    let Some((os @ ("linux" | "macos"), arch @ ("x86_64" | "aarch64"))) = platform.split_once('-') else {
        return DeployOutcome::Failed(format!("unknown deployment platform: {platform}"));
    };
    let Some(source) = source else {
        return DeployOutcome::Failed(format!(
            "no cached package for {platform} and tasks.auto_update.check_url is empty"
        ));
    };
    cache.register_platform(os, arch);
    if let Err(e) = cache.fetch_for_deploy(os, arch, source, proxy).await {
        return DeployOutcome::Failed(format!("cannot fetch package for {platform}: {e:#}"));
    }
    run_deploy(dir, target, listen_addr).await
}

async fn run_deploy(omnish_dir: &Path, target: &str, listen_addr: &str) -> DeployOutcome {
    let script = omnish_dir.join("deploy.sh");
    if !script.exists() {
        return DeployOutcome::Failed(format!("{} not found", script.display()));
    }

    // kill_on_drop ensures the child is terminated if the outer future is
    // cancelled (e.g. by the deploy timeout).
    let mut child = match Command::new("bash")
        .arg(&script)
        .arg(target)
        .env("OMNISH_HOME", omnish_dir)
        .env("OMNISH_DAEMON_ADDR", listen_addr)
        .env("OMNISH_DEPLOY_VERSION", omnish_common::VERSION)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return DeployOutcome::Failed(format!("spawn bash: {}", e)),
    };

    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut lines: Vec<String> = Vec::new();
        let mut marker = None;
        while let Ok(Some(line)) = reader.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() { continue; }
            if let Some(rest) = trimmed.strip_prefix(STATUS_MARKER) {
                marker.get_or_insert_with(|| rest.trim().to_owned());
                continue;
            }
            if lines.len() < STDERR_LINE_LIMIT {
                lines.push(trimmed.to_string());
            }
        }
        (lines.join(" | "), marker)
    });

    // Drain stdout so the pipe doesn't block the script.
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while reader.next_line().await.ok().flatten().is_some() {}
        });
    }

    let status = match child.wait().await {
        Ok(s) => s,
        Err(e) => return DeployOutcome::Failed(format!("wait: {}", e)),
    };
    let (stderr_msg, marker) = stderr_task.await.unwrap_or_default();
    let mut fields = marker.as_deref().unwrap_or_default().split_whitespace();
    let status_kind = fields.next();

    if !status.success() {
        if status_kind == Some("no_package") && fields.next() == Some(target) {
            if let Some(platform) = fields.next() {
                return DeployOutcome::NoPackage(platform.to_owned());
            }
        }
        let msg = match status_kind {
            Some("connect_failed") => "could not connect".to_string(),
            Some("scp_failed") => "scp failed".to_string(),
            Some("install_failed") => "remote install.sh failed".to_string(),
            _ if !stderr_msg.is_empty() => stderr_msg,
            _ => format!("exit status {}", status),
        };
        return DeployOutcome::Failed(msg);
    }
    match status_kind {
        Some("probe_failed") => DeployOutcome::ProbeFailed,
        Some("unix_socket") => DeployOutcome::UnixSocket,
        _ => DeployOutcome::Ok,
    }
}

async fn broadcast_notice(registry: &PushRegistry, level: NoticeLevel, text: String, kind: &'static str) {
    let senders: Vec<_> = {
        let map = registry.lock().await;
        map.values().cloned().collect()
    };
    for tx in senders {
        let msg = Message::NoticePush {
            level: level.clone(),
            text: text.clone(),
            kind: Some(kind.to_string()),
        };
        let _ = tx.send(msg).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the shipped script without making any remote connections.
    fn mock_remote(dir: &Path) {
        let script = concat!(
            r#"
ssh() {
    if [[ "$*" == *"uname -s; uname -m"* ]]; then
        echo probe >> "$OMNISH_HOME/probes"
        printf 'Darwin\narm64\n'
    fi
}
scp() { echo "$*" >> "$OMNISH_HOME/transfers"; }
"#,
            include_str!("../../../scripts/deploy.sh")
        );
        std::fs::write(dir.join("deploy.sh"), script).unwrap();
    }

    #[tokio::test]
    async fn first_deploy_fetches_remote_platform_once_then_works_offline() {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        mock_remote(dir);
        let source = tempfile::tempdir().unwrap();
        let package = format!("omnish-{}-macos-aarch64.tar.gz", omnish_common::VERSION);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(b"client").unwrap();
        let bytes = gz.finish().unwrap();
        for name in [&package[..], "omnish-999.0.0-macos-aarch64.tar.gz"] {
            std::fs::write(source.path().join(name), &bytes).unwrap();
        }
        let cache = UpdateCache::new(dir);
        let proxy = ProxyConfig::default();
        let result = deploy_with_cache(
            dir, "test", "", &cache, source.path().to_str(), &proxy,
        ).await;
        assert!(matches!(result, DeployOutcome::Ok));
        assert_eq!(std::fs::read_to_string(dir.join("probes")).unwrap().lines().count(), 2);
        let platform = dir.join("updates/macos-aarch64");
        assert_eq!(std::fs::read(platform.join(&package)).unwrap(), bytes);
        // Even with a newer version cached the daemon's own version wins.
        std::fs::write(platform.join("omnish-999.0.0-macos-aarch64.tar.gz"), &bytes).unwrap();
        let result = deploy_with_cache(dir, "test", "", &cache, None, &proxy).await;
        assert!(matches!(result, DeployOutcome::Ok));
        let transfers = std::fs::read_to_string(dir.join("transfers")).unwrap();
        assert_eq!(transfers.lines().filter(|l| l.contains(&package)).count(), 2);
        assert!(!transfers.contains("999.0.0"));
    }

    #[tokio::test]
    async fn empty_platform_dir_without_source_fails_before_copy() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        mock_remote(dir);
        std::fs::create_dir_all(dir.join("updates/macos-aarch64")).unwrap();
        let cache = UpdateCache::new(dir);
        let outcome = deploy_with_cache(dir, "test", "", &cache, None, &ProxyConfig::default()).await;
        assert!(matches!(outcome, DeployOutcome::Failed(msg) if msg.contains("macos-aarch64")));
        assert!(!dir.join("transfers").exists());
    }

    #[test]
    fn parse_target_valid() {
        assert_eq!(parse_target("alice@host1"), Some("alice@host1".into()));
        assert_eq!(parse_target("  bob@server.local  "), Some("bob@server.local".into()));
        assert_eq!(parse_target("u@1.2.3.4"), Some("u@1.2.3.4".into()));
        // Host-only: ssh defaults user from config / $USER.
        assert_eq!(parse_target("host1"), Some("host1".into()));
        assert_eq!(parse_target("  server.local  "), Some("server.local".into()));
    }

    #[test]
    fn parse_target_invalid() {
        assert_eq!(parse_target(""), None);
        assert_eq!(parse_target("@host"), None);
        assert_eq!(parse_target("user@"), None);
        assert_eq!(parse_target("user@host;rm -rf /"), None);
        assert_eq!(parse_target("u s@host"), None);
        assert_eq!(parse_target("user@ho st"), None);
        assert_eq!(parse_target("user@$(evil)"), None);
        assert_eq!(parse_target("host;rm"), None);
        assert_eq!(parse_target("ho st"), None);
    }
}
