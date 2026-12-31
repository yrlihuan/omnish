//! Scheduled tasks in ConfigQuery / ConfigUpdate. Only built-ins go through
//! the daemon.toml schema. A user edit always operates on one task file.
use super::{lock_task_operation_for_command, HandlerCtx};
use anyhow::{anyhow, bail, ensure, Result};
use omnish_common::config::DaemonConfig;
use omnish_daemon::host_registry::HostAgent;
use omnish_daemon::task_mgr::{create_all_tasks, validate_builtin};
use omnish_daemon::task_store::{load_task_files, validate_task_name, TaskFileConfig};
use omnish_protocol::message::{ConfigChange, ConfigHandlerInfo, ConfigItem, ConfigItemKind};
use std::fmt::Write;

pub(super) const USER_PREFIX: &str = "tasks.user_tasks.";
const BUILTIN_PREFIX: &str = "tasks.built_in_tasks.";

fn item(path: String, label: &str, kind: ConfigItemKind) -> ConfigItem {
    ConfigItem {
        path,
        label: label.to_owned(),
        kind,
        prefills: vec![],
    }
}

fn label(path: String, text: &str) -> ConfigItem {
    item(path, text, ConfigItemKind::Label)
}

// A stable, single path component, independent of host order, dots, and locale.
// Only keys from the current file or the live registry can be applied.
fn target_key(target: &str) -> String {
    let mut key = String::with_capacity(target.len() * 2);
    for b in target.as_bytes() {
        write!(key, "{b:02x}").unwrap();
    }
    key
}

fn matches_agent(target: &str, agent: &HostAgent) -> bool {
    let (user, host) = target
        .split_once('@')
        .map_or((None, target), |(u, h)| (Some(u), h));
    user.is_none_or(|u| u.eq_ignore_ascii_case(&agent.user))
        && omnish_common::host::hosts_match(host, &agent.hostname)
}

struct Choice {
    target: String,
    selected: bool,
    online: bool,
}

fn targets(config: &TaskFileConfig, agents: &[HostAgent]) -> Vec<Choice> {
    let mut choices: Vec<Choice> = Vec::new();
    for target in &config.targets {
        if choices.iter().any(|c| c.target == *target) {
            continue;
        }
        choices.push(Choice {
            target: target.clone(),
            selected: true,
            online: agents.iter().any(|a| matches_agent(target, a)),
        });
    }
    for agent in agents {
        if config
            .targets
            .iter()
            .any(|t| t.contains('@') && matches_agent(t, agent))
        {
            continue;
        }
        if [&agent.user, &agent.hostname].iter().any(|v| {
            v.is_empty() || v.trim() != *v || v.contains(['@', ',']) || v.contains(char::is_control)
        }) {
            continue;
        }
        choices.push(Choice {
            target: format!("{}@{}", agent.user, agent.hostname),
            selected: false,
            online: true,
        });
    }
    choices
}

fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn available_models(ctx: &HandlerCtx, config: &DaemonConfig) -> Vec<String> {
    ctx.llm()
        .list_backends()
        .into_iter()
        .map(|b| b.name)
        .filter(|name| {
            !name.is_empty()
                && name.trim() == name
                && !name.contains(char::is_control)
                && config.llm.backends.contains_key(name)
        })
        .collect()
}

pub(super) fn populate(
    ctx: &HandlerCtx,
    config: &DaemonConfig,
    agents: &[HostAgent],
    items: &mut Vec<ConfigItem>,
    handlers: &mut Vec<ConfigHandlerInfo>,
) {
    // The scheduler's active set omits disabled jobs. Read both authoritative
    // sources, including invalid files whose previous schedule may still run.
    for task in create_all_tasks(&config.tasks) {
        let prefix = format!("{BUILTIN_PREFIX}{}", task.name());
        let enabled = format!("{prefix}.enabled");
        if let Some(toggle) = items.iter_mut().find(|i| i.path == enabled) {
            toggle.kind = ConfigItemKind::Toggle {
                value: task.enabled(),
            };
        }
        items.push(label(
            format!("{prefix}.schedule"),
            &printable(task.schedule()),
        ));
        if let Err(e) = validate_builtin(&config.tasks, task.name()) {
            items.push(label(
                format!("{prefix}.error"),
                &format!("⚠ {}", printable(&e.to_string())),
            ));
        }
    }

    let (files, errors) = load_task_files(&ctx.task_ctx.daemon.omnish_dir);
    let models = available_models(ctx, config);
    if files.is_empty() && errors.is_empty() {
        items.push(label(format!("{USER_PREFIX}_empty"), "No user tasks"));
    }
    for (name, cfg) in files {
        let prefix = format!("{USER_PREFIX}{name}");
        items.push(item(
            format!("{prefix}.enabled"),
            "Enabled",
            ConfigItemKind::Toggle { value: cfg.enabled },
        ));
        items.push(label(
            format!("{prefix}.schedule"),
            &printable(&cfg.schedule),
        ));

        // Empty is distinct from every admissible backend name, even one
        // named exactly like the translated "Follow task default" label.
        let mut options = vec![String::new()];
        options.extend(models.iter().cloned());
        let selected = match &cfg.model {
            None => 0,
            Some(name) => options.iter().position(|o| o == name).unwrap_or_else(|| {
                options.push(format!("⚠ {}", printable(name)));
                options.len() - 1
            }),
        };
        items.push(item(
            format!("{prefix}.model"),
            "Model",
            ConfigItemKind::Select { options, selected },
        ));
        handlers.push(ConfigHandlerInfo {
            path: format!("{prefix}.targets"),
            label: "Targets".into(),
            handler: "task_targets".into(),
        });
        for choice in targets(&cfg, agents) {
            let path = format!("{prefix}.targets.{}", target_key(&choice.target));
            let mut display = printable(&choice.target);
            if !choice.online {
                display.push_str(" (offline)");
            }
            items.push(item(
                path,
                &display,
                ConfigItemKind::Toggle {
                    value: choice.selected,
                },
            ));
        }
    }
    for (idx, (name, error)) in errors.into_iter().enumerate() {
        let prefix = format!("{USER_PREFIX}_error{idx}");
        handlers.push(ConfigHandlerInfo {
            path: prefix.clone(),
            handler: String::new(),
            label: format!("⚠ {}", printable(&name)),
        });
        // TOML diagnostics may include the source line (e.g. a prompt).
        // Send just the location and the cause to the menu.
        let mut lines = error.lines().filter(|s| !s.trim().is_empty());
        if let Some(first) = lines.next() {
            items.push(label(format!("{prefix}.location"), &printable(first)));
        }
        if let Some(cause) = lines.next_back() {
            items.push(label(format!("{prefix}.cause"), &printable(cause)));
        }
    }
}

fn update(
    mut cfg: TaskFileConfig,
    changes: &[ConfigChange],
    prefix: &str,
    agents: &[HostAgent],
    models: &[String],
) -> Result<TaskFileConfig> {
    let mut edits = std::collections::HashMap::new();
    for change in changes {
        let field = change
            .path
            .strip_prefix(prefix)
            .ok_or_else(|| anyhow!("edit one task at a time"))?;
        match field {
            "enabled" => cfg.enabled = change.value.parse()?,
            "model" => {
                let name = &change.value;
                ensure!(
                    name.is_empty() || models.contains(name),
                    "backend '{}' is unavailable",
                    name
                );
                cfg.model = (!name.is_empty()).then(|| name.clone());
            }
            _ => {
                let key = field
                    .strip_prefix("targets.")
                    .ok_or_else(|| anyhow!("unknown task field"))?;
                edits.insert(key, change.value.parse::<bool>()?);
            }
        }
    }
    if !edits.is_empty() {
        cfg.targets = targets(&cfg, agents)
            .into_iter()
            .filter_map(|row| {
                let selected = edits
                    .remove(target_key(&row.target).as_str())
                    .unwrap_or(row.selected);
                selected.then_some(row.target)
            })
            .collect();
        ensure!(edits.is_empty(), "host list changed, reopen /config");
    }
    Ok(cfg)
}

pub(super) async fn save(ctx: &HandlerCtx, changes: &[ConfigChange]) -> Result<()> {
    let Some((name, _)) = changes
        .first()
        .and_then(|c| c.path.strip_prefix(USER_PREFIX))
        .and_then(|p| p.split_once('.'))
    else {
        bail!("invalid task update");
    };
    validate_task_name(name).map_err(anyhow::Error::msg)?;
    let prefix = format!("{USER_PREFIX}{name}.");
    // Same lock order as /tasks edit. Re-read inside save_agent so unrelated
    // changes since the menu was opened cannot be overwritten.
    let _guard =
        lock_task_operation_for_command(ctx, name, "edit task").map_err(anyhow::Error::msg)?;
    let mut mgr = ctx.task_mgr.lock().await;
    let agents: Vec<_> = ctx
        .host_registry
        .lock()
        .await
        .list()
        .into_iter()
        .cloned()
        .collect();
    let models = available_models(ctx, &ctx.opts.daemon_config.read().unwrap());
    mgr.save_agent(&ctx.task_ctx, name, |old| {
        let cfg = old.ok_or_else(|| format!("task '{name}' no longer exists"))?;
        update(cfg, changes, &prefix, &agents, &models).map_err(|e| e.to_string())
    })
    .await
    .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{save_config_changes, tests::test_handler_ctx};
    use super::*;
    use omnish_daemon::task_store::{read_task_config, task_config_path};
    use omnish_llm::factory::MultiBackend;
    use omnish_protocol::message::HostHello;
    use std::{fs, sync::Arc};

    fn change(field: &str, value: &str) -> ConfigChange {
        ConfigChange {
            path: format!("{USER_PREFIX}demo.{field}"),
            value: value.to_string(),
        }
    }

    async fn setup(ctx: &HandlerCtx) {
        let config: DaemonConfig = toml::from_str(
            r#"
[llm]
default = "test"
[llm.backends.test]
backend_type = "anthropic"
model = "test"
api_key_cmd = "echo test"
"#,
        )
        .unwrap();
        *ctx.llm_holder.write().unwrap() =
            Arc::new(MultiBackend::new(&config.llm, None, None).unwrap());
        *ctx.opts.daemon_config.write().unwrap() = config;
        ctx.task_mgr
            .lock()
            .await
            .save_agent(&ctx.task_ctx, "demo", |_| {
                Ok(TaskFileConfig {
                    prompt: "check".into(),
                    schedule: "0 * * * *".into(),
                    targets: vec!["a@offline".into()],
                    ..Default::default()
                })
            })
            .await
            .unwrap();
        let mut registry = ctx.host_registry.lock().await;
        for (i, user) in ["alice", "bob"].iter().enumerate() {
            registry.register(
                i as u64,
                HostHello {
                    user: user.to_string(),
                    hostname: "work.local".into(),
                    platform: "linux".into(),
                    client_addr: None,
                    version: String::new(),
                    os_version: String::new(),
                    capabilities: vec![],
                },
            );
        }
    }

    async fn query(ctx: &HandlerCtx) -> (Vec<ConfigItem>, Vec<ConfigHandlerInfo>) {
        let config = ctx.opts.daemon_config.read().unwrap().clone();
        let agents: Vec<_> = ctx
            .host_registry
            .lock()
            .await
            .list()
            .into_iter()
            .cloned()
            .collect();
        let (mut items, mut handlers) = crate::config_schema::build_config_items(&config, &[], &[]);
        populate(ctx, &config, &agents, &mut items, &mut handlers);
        (items, handlers)
    }

    #[tokio::test]
    async fn task_menu_lists_all_sources_and_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_handler_ctx(dir.path()).await;
        setup(&ctx).await;
        fs::write(task_config_path(dir.path(), "broken"), "invalid = [").unwrap();
        save_config_changes(&ctx, &[change("enabled", "false")])
            .await
            .unwrap();
        let (items, handlers) = query(&ctx).await;
        assert!(handlers.iter().any(|h| h.label.contains("broken")));
        assert!(items.iter().any(|i| i.label.contains("invalid TOML")));
        assert!(handlers.iter().any(|h| h.handler == "task_targets"));
        for task in create_all_tasks(&Default::default()) {
            let prefix = format!("{BUILTIN_PREFIX}{}.", task.name());
            assert!(items.iter().any(|i| i.path == format!("{prefix}enabled")
                && matches!(i.kind, ConfigItemKind::Toggle { .. })));
            assert!(items.iter().any(|i| i.path == format!("{prefix}schedule")));
            assert!(!items.iter().any(|i| i.path.starts_with(&prefix)
                && (i.path.contains(".targets.") || i.path.ends_with(".model"))));
        }
        let find = |field: &str| {
            items
                .iter()
                .find(|i| i.path == change(field, "").path)
                .unwrap()
        };
        assert!(matches!(
            find("enabled").kind,
            ConfigItemKind::Toggle { value: false }
        ));
        assert_eq!(find("schedule").label, "0 0 * * * *");
        assert!(
            matches!(&find("model").kind,ConfigItemKind::Select{options,selected:0} if options==&["","test"])
        );
        assert!(items.iter().any(|i| i.label == "a@offline (offline)"
            && matches!(i.kind, ConfigItemKind::Toggle { value: true })));
        assert!(items.iter().any(|i| i.label == "bob@work.local"
            && matches!(i.kind, ConfigItemKind::Toggle { value: false })));
    }

    #[tokio::test]
    async fn task_menu_merges_target_changes_and_preserves_session() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_handler_ctx(dir.path()).await;
        setup(&ctx).await;
        let tid = ctx.conv_mgr.find_or_create_task_thread("demo");
        let (items, _) = query(&ctx).await;
        let add = |name: &str| ConfigChange {
            path: items.iter().find(|i| i.label == name).unwrap().path.clone(),
            value: "true".into(),
        };
        // A concurrent edit between opening the menu and saving is retained.
        ctx.task_mgr
            .lock()
            .await
            .save_agent(&ctx.task_ctx, "demo", |old| {
                let mut cfg = old.unwrap();
                cfg.prompt = "new".into();
                cfg.targets.push("backup@offline".into());
                Ok(cfg)
            })
            .await
            .unwrap();
        save_config_changes(&ctx, &[add("alice@work.local"), add("bob@work.local")])
            .await
            .unwrap();
        save_config_changes(&ctx, &[change("model", "test")])
            .await
            .unwrap();
        let read = || read_task_config(dir.path(), "demo").unwrap();
        let cfg = read();
        assert_eq!(
            cfg.targets,
            [
                "a@offline",
                "backup@offline",
                "alice@work.local",
                "bob@work.local"
            ]
        );
        assert_eq!(cfg.model.as_deref(), Some("test"));
        assert_eq!(cfg.prompt, "new");
        save_config_changes(&ctx, &[change("model", "")])
            .await
            .unwrap();
        assert!(read().model.is_none());
        assert_eq!(ctx.conv_mgr.find_task_thread("demo"), Some(tid));
        for enabled in [false, true] {
            save_config_changes(&ctx, &[change("enabled", &enabled.to_string())])
                .await
                .unwrap();
            assert_eq!(read().enabled, enabled);
            let mut mgr = ctx.task_mgr.lock().await;
            assert_eq!(mgr.list().len(), usize::from(enabled));
            let report = mgr.reload_agent_files(&ctx.task_ctx).await;
            assert!(
                report.added.is_empty()
                    && report.updated.is_empty()
                    && report.removed.is_empty()
                    && report.failed.is_empty()
            );
        }
        assert!(!ctx.opts.config_path.exists());
    }

    #[tokio::test]
    async fn task_menu_rejects_busy_empty_stale_and_mixed_edits() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_handler_ctx(dir.path()).await;
        setup(&ctx).await;
        let path = task_config_path(dir.path(), "demo");
        let old = fs::read(&path).unwrap();
        let lease = omnish_daemon::agent_task::try_acquire_task_run(
            ctx.task_ctx.agent_runtime.as_ref().unwrap(),
            "demo",
        )
        .unwrap();
        assert!(save_config_changes(&ctx, &[change("enabled", "false")])
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("busy"));
        drop(lease);
        let target =
            |name: &str, value: &str| change(&format!("targets.{}", target_key(name)), value);
        ctx.host_registry.lock().await.remove_conn(0);
        for edits in [
            vec![target("a@offline", "false")],
            vec![target("alice@work.local", "true")],
            vec![change("model", "missing")],
            vec![
                change("enabled", "false"),
                ConfigChange {
                    path: "tasks.user_tasks.other.enabled".into(),
                    value: "false".into(),
                },
            ],
            vec![change("prompt", "not allowed")],
        ] {
            assert!(save_config_changes(&ctx, &edits).await.is_err());
            assert_eq!(fs::read(&path).unwrap(), old);
            assert_eq!(ctx.task_mgr.lock().await.list().len(), 1);
        }
        save_config_changes(
            &ctx,
            &[
                target("a@offline", "false"),
                target("bob@work.local", "true"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            read_task_config(dir.path(), "demo").unwrap().targets,
            ["bob@work.local"]
        );
    }

    #[tokio::test]
    async fn task_menu_builtin_toggle_updates_only_daemon_config() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_handler_ctx(dir.path()).await;
        setup(&ctx).await;
        let path = &ctx.opts.config_path;
        fs::write(path, "[tasks.disconnect_sweep]\nenabled = true\n").unwrap();
        let config = crate::config_watcher::read_config(path).unwrap();
        ctx.task_mgr
            .lock()
            .await
            .reload_builtins(&config.tasks, &ctx.task_ctx)
            .await;
        let user = task_config_path(dir.path(), "demo");
        let before = fs::read(&user).unwrap();
        for enabled in [false, true] {
            let edit = ConfigChange {
                path: format!("{BUILTIN_PREFIX}disconnect_sweep.enabled"),
                value: enabled.to_string(),
            };
            save_config_changes(&ctx, &[edit]).await.unwrap();
            assert_eq!(
                crate::config_watcher::read_config(path).unwrap().tasks["disconnect_sweep"]
                    .get_bool("enabled", !enabled),
                enabled
            );
            let jobs = ctx.task_mgr.lock().await.list();
            assert_eq!(
                jobs.iter().any(|(name, _, _)| name == "disconnect_sweep"),
                enabled
            );
            assert!(jobs.iter().any(|(name, _, _)| name == "demo"));
            assert_eq!(fs::read(&user).unwrap(), before);
        }
    }
}
