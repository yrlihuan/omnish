//! File-based storage for user-defined scheduled agent tasks.
//!
//! Each task lives in `~/.omnish/tasks/<name>.toml`. Built-in maintenance
//! tasks remain configured in `daemon.toml`.

use omnish_common::config::task_workspace_name;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const BUILTIN_TASK_NAMES: &[&str] = &[
    "house_keeping",
    "hourly_summary",
    "daily_notes",
    "auto_update",
    "thread_summary",
    "plugin_bundle",
    "writer_idle",
    "disconnect_sweep",
];

const DEFAULT_TASK_TIMEOUT_SECS: u64 = 600;

fn default_true() -> bool {
    true
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TASK_TIMEOUT_SECS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskFileConfig {
    #[serde(default)]
    pub schedule: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for TaskFileConfig {
    fn default() -> Self {
        Self {
            schedule: String::new(),
            enabled: true,
            targets: Vec::new(),
            prompt: String::new(),
            timeout_secs: DEFAULT_TASK_TIMEOUT_SECS,
        }
    }
}

impl TaskFileConfig {
    pub fn validate_and_normalize(mut self, name: &str) -> Result<Self, String> {
        validate_task_name(name)?;
        self.schedule = validate_schedule(&self.schedule)?;
        if self.targets.is_empty() {
            return Err("targets must not be empty".to_string());
        }
        let mut targets = Vec::with_capacity(self.targets.len());
        for target in &self.targets {
            let target = target.trim();
            if target.is_empty() {
                return Err("targets contains an empty entry".to_string());
            }
            if target.contains(',') {
                return Err(format!(
                    "target '{}' must not contain ','; use a separate targets entry",
                    target
                ));
            }
            targets.push(target.to_string());
        }
        self.targets = targets;
        if self.prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_string());
        }
        if self.timeout_secs == 0 {
            return Err("timeout_secs must be greater than 0".to_string());
        }
        Ok(self)
    }
}

pub fn is_builtin_task_name(name: &str) -> bool {
    BUILTIN_TASK_NAMES.contains(&name)
}

pub fn validate_task_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("task name must not be empty".to_string());
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("task name must not be empty".to_string());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "invalid task name '{}': must match [A-Za-z0-9][A-Za-z0-9_-]*",
            name
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!(
            "invalid task name '{}': must match [A-Za-z0-9][A-Za-z0-9_-]*",
            name
        ));
    }
    if is_builtin_task_name(name) {
        return Err(format!(
            "task '{}' collides with a built-in task name",
            name
        ));
    }
    Ok(())
}

pub fn validate_schedule(expr: &str) -> Result<String, String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("schedule must not be empty".to_string());
    }
    let normalized = crate::task_mgr::normalize_cron(trimmed);
    tokio_cron_scheduler::Job::new_async_tz(&normalized, chrono::Local, |_uuid, _lock| {
        Box::pin(async {})
    })
    .map_err(|e| format!("invalid schedule '{}': {}", trimmed, e))?;
    Ok(normalized)
}

pub fn tasks_dir(omnish_dir: &Path) -> PathBuf {
    omnish_dir.join("tasks")
}

pub fn task_config_path(omnish_dir: &Path, name: &str) -> PathBuf {
    tasks_dir(omnish_dir).join(format!("{}.toml", name))
}

pub fn run_log_path(omnish_dir: &Path, name: &str) -> PathBuf {
    omnish_dir
        .join("logs")
        .join("tasks")
        .join(format!("{}.jsonl", task_workspace_name(name)))
}

pub fn read_task_config(omnish_dir: &Path, name: &str) -> Result<TaskFileConfig, String> {
    validate_task_name(name)?;
    let path = task_config_path(omnish_dir, name);
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    let config: TaskFileConfig =
        toml::from_str(&content).map_err(|e| format!("invalid TOML in {}: {}", path.display(), e))?;
    config.validate_and_normalize(name)
}

pub fn write_task_config(
    omnish_dir: &Path,
    name: &str,
    config: TaskFileConfig,
) -> Result<TaskFileConfig, String> {
    let config = config.validate_and_normalize(name)?;
    let dir = tasks_dir(omnish_dir);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create {}: {}", dir.display(), e))?;
    let path = task_config_path(omnish_dir, name);
    let tmp = dir.join(format!(
        ".{}.toml.tmp.{}",
        name,
        std::process::id()
    ));
    let content = toml::to_string_pretty(&config)
        .map_err(|e| format!("failed to serialize task '{}': {}", name, e))?;
    std::fs::write(&tmp, format!("{}\n", content))
        .map_err(|e| format!("failed to write {}: {}", tmp.display(), e))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to replace {}: {}", path.display(), e));
    }
    Ok(config)
}

pub fn delete_task_config(omnish_dir: &Path, name: &str) -> Result<(), String> {
    validate_task_name(name)?;
    let path = task_config_path(omnish_dir, name);
    std::fs::remove_file(&path).map_err(|e| format!("failed to delete {}: {}", path.display(), e))
}

pub type TaskLoadResult = (Vec<(String, TaskFileConfig)>, Vec<(String, String)>);

/// Load all valid task files. Returns valid configs plus (file name, error)
/// pairs for malformed/invalid files; invalid tasks are skipped, not fatal.
pub fn load_task_files(omnish_dir: &Path) -> TaskLoadResult {
    let dir = tasks_dir(omnish_dir);
    let mut valid = Vec::new();
    let mut errors = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (valid, errors),
        Err(e) => {
            errors.push((
                dir.display().to_string(),
                format!("failed to read tasks directory: {}", e),
            ));
            return (valid, errors);
        }
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() || path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        match read_task_config(omnish_dir, stem) {
            Ok(config) => valid.push((stem.to_string(), config)),
            Err(e) => errors.push((stem.to_string(), e)),
        }
    }
    valid.sort_by(|a, b| a.0.cmp(&b.0));
    errors.sort_by(|a, b| a.0.cmp(&b.0));
    (valid, errors)
}

pub fn load_run_logs(omnish_dir: &Path, name: &str) -> Result<Vec<serde_json::Value>, String> {
    let path = run_log_path(omnish_dir, name);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("failed to read {}: {}", path.display(), e)),
    };
    Ok(content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect())
}

pub fn last_run_entry(omnish_dir: &Path, name: &str) -> Option<serde_json::Value> {
    load_run_logs(omnish_dir, name).ok()?.into_iter().last()
}

/// Shell-like argument splitting for `/tasks` commands.
pub fn shell_split(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            '\\' if !in_single => {
                if in_double {
                    match chars.peek().copied() {
                        Some('"') | Some('\\') | Some('\'') => {
                            current.push(chars.next().unwrap());
                        }
                        _ => current.push('\\'),
                    }
                } else if let Some(next) = chars.next() {
                    current.push(next);
                } else {
                    return Err("trailing backslash".to_string());
                }
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    args.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unterminated quote".to_string());
    }
    if has_token {
        args.push(current);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_split_handles_quotes() {
        let args = shell_split(
            r#"new host_health --schedule "0 * * * *" --prompt 'check all hosts'"#,
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "new",
                "host_health",
                "--schedule",
                "0 * * * *",
                "--prompt",
                "check all hosts"
            ]
        );
        assert!(shell_split("new x --prompt \"unterminated").is_err());
    }

    #[test]
    fn task_names_and_schedules_are_validated() {
        assert!(validate_task_name("host_health-1").is_ok());
        assert!(validate_task_name("巡检").is_err());
        assert!(validate_task_name("house_keeping").is_err());
        assert_eq!(validate_schedule("0 * * * *").unwrap(), "0 0 * * * *");
        assert!(validate_schedule("not a cron").is_err());
    }

    #[test]
    fn task_config_roundtrip_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let config = TaskFileConfig {
            schedule: "0 * * * *".to_string(),
            enabled: true,
            targets: vec!["huan@mbpro".to_string()],
            prompt: "collect status".to_string(),
            timeout_secs: 120,
        };
        let written = write_task_config(dir.path(), "host_health", config).unwrap();
        assert_eq!(written.schedule, "0 0 * * * *");
        let read = read_task_config(dir.path(), "host_health").unwrap();
        assert_eq!(read.targets, vec!["huan@mbpro"]);
        assert_eq!(read.timeout_secs, 120);
        let (valid, errors) = load_task_files(dir.path());
        assert_eq!(valid.len(), 1);
        assert!(errors.is_empty());
        // Subdirectories (workspaces) are ignored.
        std::fs::create_dir_all(dir.path().join("tasks/host_health")).unwrap();
        let (valid, errors) = load_task_files(dir.path());
        assert_eq!(valid.len(), 1);
        assert!(errors.is_empty());
    }

    #[test]
    fn targets_reject_embedded_commas() {
        let cfg = TaskFileConfig {
            schedule: "0 * * * *".to_string(),
            enabled: true,
            targets: vec!["test@host,test@second".to_string()],
            prompt: "p".to_string(),
            timeout_secs: 600,
        };
        assert!(cfg.validate_and_normalize("demo").is_err());
    }

    #[test]
    fn invalid_and_builtin_named_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let tasks_dir = tasks_dir(dir.path());
        std::fs::create_dir_all(&tasks_dir).unwrap();
        std::fs::write(tasks_dir.join("broken.toml"), "schedule = [").unwrap();
        std::fs::write(
            tasks_dir.join("house_keeping.toml"),
            "schedule = \"0 * * * *\"\n",
        )
        .unwrap();
        let (valid, errors) = load_task_files(dir.path());
        assert!(valid.is_empty());
        assert_eq!(errors.len(), 2);
    }
}
