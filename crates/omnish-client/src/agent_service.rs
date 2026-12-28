//! Per-user service management for the headless omnish agent.
//!
//! Linux uses a systemd user unit (`omnish-agent.service`), macOS uses a
//! LaunchAgent (`dev.omnish.agent`). No root privileges and no SSH are needed:
//! commands are run locally, typically from a connected omnish client.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
const SERVICE_NAME: &str = "omnish-agent.service";

#[cfg(target_os = "macos")]
const LAUNCHD_LABEL: &str = "dev.omnish.agent";

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn agent_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("resolve current executable")?;
    let s = exe.to_string_lossy().to_string();
    if let Some(stripped) = s.strip_suffix(" (deleted)") {
        Ok(PathBuf::from(stripped))
    } else {
        Ok(exe)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().context("resolve home directory")
}

/// Environment overrides that affect how the agent finds its config, auth
/// token, daemon address and plugin/state directory. The service manager does
/// not inherit the invoking shell's environment, so these must be written
/// into the service definition explicitly.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn env_overrides() -> Vec<(String, String)> {
    const KEYS: [&str; 3] = ["OMNISH_HOME", "OMNISH_CLIENT_CONFIG", "OMNISH_SOCKET"];
    KEYS.iter()
        .filter_map(|k| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| (k.to_string(), v))
        })
        .collect()
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "linux", test))]
fn systemd_escape_value(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

#[cfg(any(target_os = "linux", test))]
fn render_systemd_unit(exe: &Path, env: &[(String, String)]) -> String {
    let exe_str = exe.to_string_lossy();
    let exec = if exe_str.chars().any(char::is_whitespace) {
        format!("\"{}\"", exe_str.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        exe_str.to_string()
    };
    let env_block: String = env
        .iter()
        .map(|(k, v)| {
            format!(
                "Environment=\"{}={}\"\n",
                systemd_escape_value(k),
                systemd_escape_value(v)
            )
        })
        .collect();
    format!(
        "[Unit]\n\
         Description=omnish headless agent\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec} agent\n\
         {env_block}Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

#[cfg(any(target_os = "macos", test))]
fn render_launchd_plist(label: &str, exe: &Path, env: &[(String, String)]) -> String {
    let env_block = if env.is_empty() {
        String::new()
    } else {
        let mut block = String::from("    <key>EnvironmentVariables</key>\n    <dict>\n");
        for (k, v) in env {
            block.push_str(&format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(k),
                xml_escape(v)
            ));
        }
        block.push_str("    </dict>\n");
        block
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>agent</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Background</string>
{}</dict>
</plist>
"#,
        xml_escape(label),
        xml_escape(&exe.to_string_lossy()),
        env_block,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn output_error(context: &str, out: &std::process::Output) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    if detail.is_empty() {
        anyhow::anyhow!("{} (exit {})", context, out.status)
    } else {
        anyhow::anyhow!("{}: {}", context, detail)
    }
}

#[cfg(target_os = "linux")]
fn unit_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir()?.join(".config"),
    };
    Ok(base.join("systemd/user").join(SERVICE_NAME))
}

#[cfg(target_os = "linux")]
fn run_systemctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .with_context(|| format!("run systemctl --user {}", args.join(" ")))
}

#[cfg(target_os = "linux")]
fn write_unit(exe: &Path, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, render_systemd_unit(exe, &env_overrides()))
        .with_context(|| format!("write {}", path.display()))
}

#[cfg(target_os = "linux")]
fn is_missing_unit_error(out: &std::process::Output) -> bool {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let unit = SERVICE_NAME.to_ascii_lowercase();
    // Only ignore failures where the same diagnostic line explicitly says
    // our unit is missing/not loaded. A generic "No such file or directory"
    // from another line (e.g. a failed user-bus connection) must stay an
    // error so uninstall keeps the unit file.
    text.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains(&unit)
            && (line.contains("not loaded")
                || line.contains("not found")
                || line.contains("does not exist")
                || line.contains("no such file")
                || line.contains("could not find"))
    })
}

#[cfg(target_os = "linux")]
fn ensure_unit() -> Result<PathBuf> {
    let path = unit_path()?;
    // Always rewrite the unit so current OMNISH_* environment overrides are
    // applied (including removed overrides) when enabling/re-enabling.
    let exe = agent_executable()?;
    write_unit(&exe, &path)?;
    let reload = run_systemctl(&["daemon-reload"])?;
    if !reload.status.success() {
        return Err(output_error("systemctl --user daemon-reload failed", &reload));
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
pub fn install() -> Result<String> {
    let exe = agent_executable()?;
    let path = unit_path()?;
    write_unit(&exe, &path)?;
    let reload = run_systemctl(&["daemon-reload"])?;
    if !reload.status.success() {
        return Err(output_error("systemctl --user daemon-reload failed", &reload));
    }
    let enable = run_systemctl(&["enable", "--now", SERVICE_NAME])?;
    if !enable.status.success() {
        return Err(output_error("systemctl --user enable --now failed", &enable));
    }
    Ok(format!(
        "Installed and started {} ({})",
        SERVICE_NAME,
        path.display()
    ))
}

#[cfg(target_os = "linux")]
pub fn enable() -> Result<String> {
    let path = ensure_unit()?;
    let enable = run_systemctl(&["enable", "--now", SERVICE_NAME])?;
    if !enable.status.success() {
        return Err(output_error("systemctl --user enable --now failed", &enable));
    }
    Ok(format!(
        "Enabled and started {} ({})",
        SERVICE_NAME,
        path.display()
    ))
}

#[cfg(target_os = "linux")]
pub fn disable() -> Result<String> {
    let out = run_systemctl(&["disable", "--now", SERVICE_NAME])?;
    if !out.status.success() {
        return Err(output_error("systemctl --user disable --now failed", &out));
    }
    Ok(format!("Disabled and stopped {}", SERVICE_NAME))
}

#[cfg(target_os = "linux")]
pub fn status() -> Result<String> {
    let path = unit_path()?;
    let installed = path.exists();

    let active_out = Command::new("systemctl")
        .args(["--user", "is-active", SERVICE_NAME])
        .output()
        .context("run systemctl --user is-active")?;
    let active = String::from_utf8_lossy(&active_out.stdout).trim().to_string();

    let enabled_out = Command::new("systemctl")
        .args(["--user", "is-enabled", SERVICE_NAME])
        .output()
        .context("run systemctl --user is-enabled")?;
    let enabled = String::from_utf8_lossy(&enabled_out.stdout).trim().to_string();

    Ok(format!(
        "unit: {} ({})\nactive: {}\nenabled: {}",
        path.display(),
        if installed { "installed" } else { "not installed" },
        if active.is_empty() { "unknown" } else { &active },
        if enabled.is_empty() { "unknown" } else { &enabled },
    ))
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<String> {
    let path = unit_path()?;
    let disable = run_systemctl(&["disable", "--now", SERVICE_NAME])?;
    if !disable.status.success() && !is_missing_unit_error(&disable) {
        return Err(output_error(
            "systemctl --user disable --now failed; unit kept",
            &disable,
        ));
    }
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("remove {}", path.display()))?;
    }
    let reload = run_systemctl(&["daemon-reload"])?;
    if !reload.status.success() {
        return Err(output_error("systemctl --user daemon-reload failed", &reload));
    }
    Ok(format!("Removed {}", path.display()))
}

#[cfg(target_os = "macos")]
fn plist_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", LAUNCHD_LABEL)))
}

#[cfg(target_os = "macos")]
fn run_launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("launchctl")
        .args(args)
        .output()
        .with_context(|| format!("run launchctl {}", args.join(" ")))
}

#[cfg(target_os = "macos")]
fn launchd_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

#[cfg(target_os = "macos")]
fn launchd_service() -> String {
    format!("{}/{}", launchd_domain(), LAUNCHD_LABEL)
}

#[cfg(target_os = "macos")]
fn write_plist(exe: &Path, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, render_launchd_plist(LAUNCHD_LABEL, exe, &env_overrides()))
        .with_context(|| format!("write {}", path.display()))
}

#[cfg(target_os = "macos")]
fn is_launchd_missing_error(out: &std::process::Output) -> bool {
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
    .to_ascii_lowercase();
    text.contains("could not find")
        || text.contains("no such process")
        || text.contains("not found")
        || text.contains("does not exist")
}

#[cfg(target_os = "macos")]
fn bootstrap_plist(path: &Path) -> Result<()> {
    let domain = launchd_domain();
    let service = launchd_service();
    let path_str = path.to_string_lossy().to_string();
    // Remove any existing registration first (ignored if not loaded).
    let _ = run_launchctl(&["bootout", &domain, &path_str]);
    let _ = run_launchctl(&["enable", &service]);
    let out = run_launchctl(&["bootstrap", &domain, &path_str])?;
    if !out.status.success() {
        return Err(output_error("launchctl bootstrap failed", &out));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn install() -> Result<String> {
    let exe = agent_executable()?;
    let path = plist_path()?;
    write_plist(&exe, &path)?;
    bootstrap_plist(&path)?;
    Ok(format!(
        "Installed and started LaunchAgent {} ({})",
        LAUNCHD_LABEL,
        path.display()
    ))
}

#[cfg(target_os = "macos")]
pub fn enable() -> Result<String> {
    let path = plist_path()?;
    // Refresh the plist so current OMNISH_* overrides (and removals) apply.
    let exe = agent_executable()?;
    write_plist(&exe, &path)?;
    bootstrap_plist(&path)?;
    Ok(format!(
        "Enabled and started LaunchAgent {} ({})",
        LAUNCHD_LABEL,
        path.display()
    ))
}

#[cfg(target_os = "macos")]
pub fn disable() -> Result<String> {
    let path = plist_path()?;
    let path_str = path.to_string_lossy().to_string();
    let domain = launchd_domain();
    let service = launchd_service();
    let loaded = run_launchctl(&["print", &service])
        .map(|o| o.status.success())
        .unwrap_or(false);
    let out = run_launchctl(&["bootout", &domain, &path_str])?;
    if !out.status.success() && (loaded || !is_launchd_missing_error(&out)) {
        return Err(output_error("launchctl bootout failed", &out));
    }
    let disabled = run_launchctl(&["disable", &service])?;
    if !disabled.status.success() && !is_launchd_missing_error(&disabled) {
        return Err(output_error("launchctl disable failed", &disabled));
    }
    Ok(format!("Disabled and stopped LaunchAgent {}", LAUNCHD_LABEL))
}

#[cfg(target_os = "macos")]
pub fn status() -> Result<String> {
    let path = plist_path()?;
    let installed = path.exists();
    let loaded = match run_launchctl(&["print", &launchd_service()]) {
        Ok(out) => out.status.success(),
        Err(_) => false,
    };
    Ok(format!(
        "plist: {} ({})\nloaded: {}",
        path.display(),
        if installed { "installed" } else { "not installed" },
        if loaded { "yes" } else { "no" },
    ))
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<String> {
    let path = plist_path()?;
    let path_str = path.to_string_lossy().to_string();
    let domain = launchd_domain();
    let service = launchd_service();
    let loaded = run_launchctl(&["print", &service])
        .map(|o| o.status.success())
        .unwrap_or(false);
    let boot = run_launchctl(&["bootout", &domain, &path_str])?;
    if !boot.status.success() && (loaded || !is_launchd_missing_error(&boot)) {
        return Err(output_error(
            "launchctl bootout failed; plist kept",
            &boot,
        ));
    }
    let disabled = run_launchctl(&["disable", &service])?;
    if !disabled.status.success() && !is_launchd_missing_error(&disabled) {
        return Err(output_error(
            "launchctl disable failed; plist kept",
            &disabled,
        ));
    }
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(format!("Removed {}", path.display()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn install() -> Result<String> {
    anyhow::bail!("agent service install is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn enable() -> Result<String> {
    anyhow::bail!("agent service enable is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn disable() -> Result<String> {
    anyhow::bail!("agent service disable is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn status() -> Result<String> {
    anyhow::bail!("agent service status is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn uninstall() -> Result<String> {
    anyhow::bail!("agent service uninstall is not supported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_contains_exec_and_restart_policy() {
        let unit = render_systemd_unit(Path::new("/home/huan/.omnish/bin/omnish"), &[]);
        assert!(unit.contains("ExecStart=/home/huan/.omnish/bin/omnish agent"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(!unit.contains("Environment="));
    }

    #[test]
    fn systemd_unit_quotes_path_with_spaces() {
        let unit = render_systemd_unit(Path::new("/home/a b/omnish"), &[]);
        assert!(unit.contains("ExecStart=\"/home/a b/omnish\" agent"));
    }

    #[test]
    fn systemd_unit_includes_env_overrides() {
        let env = vec![
            ("OMNISH_HOME".to_string(), "/tmp/custom home".to_string()),
            ("OMNISH_SOCKET".to_string(), "tcp://host:9500".to_string()),
        ];
        let unit = render_systemd_unit(Path::new("/opt/omnish"), &env);
        assert!(unit.contains("Environment=\"OMNISH_HOME=/tmp/custom home\""));
        assert!(unit.contains("Environment=\"OMNISH_SOCKET=tcp://host:9500\""));
    }

    #[test]
    fn launchd_plist_contains_program_and_keepalive() {
        let plist = render_launchd_plist(
            "dev.omnish.agent",
            Path::new("/Users/huan/.omnish/bin/omnish"),
            &[],
        );
        assert!(plist.contains("<string>dev.omnish.agent</string>"));
        assert!(plist.contains("<string>/Users/huan/.omnish/bin/omnish</string>"));
        assert!(plist.contains("<string>agent</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(!plist.contains("<key>EnvironmentVariables</key>"));
    }

    #[test]
    fn launchd_plist_includes_env_overrides() {
        let env = vec![
            ("OMNISH_HOME".to_string(), "/tmp/custom&home".to_string()),
            ("OMNISH_CLIENT_CONFIG".to_string(), "/tmp/client.toml".to_string()),
        ];
        let plist = render_launchd_plist(
            "dev.omnish.agent",
            Path::new("/opt/omnish"),
            &env,
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<key>OMNISH_HOME</key>"));
        assert!(plist.contains("<string>/tmp/custom&amp;home</string>"));
        assert!(plist.contains("<key>OMNISH_CLIENT_CONFIG</key>"));
        assert!(plist.contains("<string>/tmp/client.toml</string>"));
    }

    #[test]
    fn xml_escape_handles_special_chars() {
        assert_eq!(xml_escape("a&b<c>\"d'"), "a&amp;b&lt;c&gt;&quot;d&apos;");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_missing_unit_error_classification() {
        use std::os::unix::process::ExitStatusExt;
        let output = |stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        assert!(is_missing_unit_error(&output(
            "Failed to disable unit: Unit omnish-agent.service not loaded."
        )));
        assert!(is_missing_unit_error(&output(
            "Unit file omnish-agent.service does not exist."
        )));
        assert!(!is_missing_unit_error(&output("")));
        // A failed user-bus connection is not evidence that the unit is gone.
        assert!(!is_missing_unit_error(&output(
            "Failed to connect to bus: No such file or directory"
        )));
        // Multi-line output where the unit and the missing-file phrase come
        // from different diagnostics must not count as a missing unit.
        assert!(!is_missing_unit_error(&output(
            "Removed \"/tmp/default.target.wants/omnish-agent.service\".\n\
             Failed to connect to bus: No such file or directory"
        )));
    }
}
