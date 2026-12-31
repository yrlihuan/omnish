//! Config schema parser and item builder.
//!
//! Parses the embedded config_schema.toml to build ConfigItem lists
//! from live DaemonConfig, and applies changes back to daemon.toml.

use std::path::Path;
use omnish_common::config::DaemonConfig;
use omnish_protocol::message::{ConfigItem, ConfigItemKind, ConfigChange, ConfigHandlerInfo};
use serde::Deserialize;

const SCHEMA_TOML: &str = include_str!("config_schema.toml");

#[derive(Debug, Deserialize)]
struct Schema {
    items: Vec<SchemaItem>,
}

#[derive(Debug, Deserialize)]
struct SchemaItem {
    path: String,
    label: String,
    kind: String,
    #[serde(default)]
    toml_key: Option<String>,
    #[serde(default)]
    options_from: Option<String>,
    #[serde(default)]
    options: Option<Vec<String>>,
    #[serde(default)]
    pub handler: Option<String>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub int_range: Option<[i64; 2]>,
    /// Select option label that represents an unset value. Selecting it
    /// removes the key from daemon.toml.
    #[serde(default)]
    pub unset_option: Option<String>,
}

fn parse_schema() -> Vec<SchemaItem> {
    let schema: Schema = toml::from_str(SCHEMA_TOML)
        .expect("config_schema.toml is invalid");
    schema.items
}

/// Traverse a dot-separated path in a toml::Value tree.
fn resolve_value(doc: &toml::Value, path: &str) -> Option<String> {
    let mut val = doc;
    for seg in path.split('.') {
        val = val.get(seg)?;
    }
    val.as_str().map(|s| s.to_string())
        .or_else(|| val.as_bool().map(|b| b.to_string()))
        .or_else(|| val.as_integer().map(|i| i.to_string()))
}

/// Extract table keys from a dot-separated path.
fn resolve_options(doc: &toml::Value, table_path: &str) -> Vec<String> {
    let mut val = doc;
    for seg in table_path.split('.') {
        match val.get(seg) {
            Some(v) => val = v,
            None => return vec![],
        }
    }
    match val.as_table() {
        Some(table) => table.keys().cloned().collect(),
        None => vec![],
    }
}

/// True when `listen_addr` is a TCP address (contains ':' and not a path).
/// We treat any non-empty value containing ':' as TCP - matches install.sh logic.
fn is_tcp_listen(addr: &str) -> bool {
    addr.contains(':') && !addr.starts_with('/') && !addr.starts_with('.')
}

/// Build ConfigItem list + handler info from live config using the embedded schema.
pub fn build_config_items(
    config: &DaemonConfig,
    plugin_metas: &[omnish_daemon::plugin::PluginConfigMeta],
    clients: &[(String, String, bool)],
) -> (Vec<ConfigItem>, Vec<ConfigHandlerInfo>) {
    let schema = parse_schema();
    let config_value = toml::Value::try_from(config)
        .expect("DaemonConfig must be Serializable");
    let tcp_mode = is_tcp_listen(&config.listen_addr);

    // Submenus and dynamic placeholders both contribute a labeled parent entry
    // to the handlers list so the client can resolve their display labels.
    let mut handlers: Vec<ConfigHandlerInfo> = schema.iter()
        .filter(|s| s.kind == "submenu" || s.kind == "dynamic")
        .filter(|s| tcp_mode || !s.path.starts_with("general.clients"))
        .map(|s| ConfigHandlerInfo {
            path: s.path.clone(),
            label: s.label.clone(),
            handler: s.handler.clone().unwrap_or_default(),
        })
        .collect();

    // Only submenus with an actual handler - label-only submenus don't form
    // a handler subtree, so their children are treated as independent items.
    let handler_paths: Vec<&str> = schema.iter()
        .filter(|s| s.handler.is_some())
        .map(|s| s.path.as_str())
        .collect();

    let mut items = Vec::new();
    for s in &schema {
        if s.kind == "submenu" {
            continue;
        }

        // Hide all clients items when daemon is on a Unix socket.
        if !tcp_mode && s.path.starts_with("general.clients") {
            continue;
        }

        // Dynamic placeholder: expand runtime items at this position
        if s.kind == "dynamic" {
            match s.source.as_deref() {
                Some("plugins") => items.extend(build_plugin_items(config, plugin_metas)),
                Some(other) => tracing::warn!("unknown dynamic source: {}", other),
                None => tracing::warn!("dynamic item {} missing source field", s.path),
            }
            continue;
        }

        // sandbox._rules placeholder: inject rules JSON data item so the client
        // can read current global rules during placeholder expansion.
        if s.path == "sandbox._rules" {
            items.push(ConfigItem {
                path: "sandbox.__rules_json".to_string(),
                label: String::new(),
                kind: ConfigItemKind::Data { value: build_rules_json(&config.sandbox.plugins) },
                prefills: vec![],
            });
            // Fall through to emit the _client:sandbox_rules placeholder label
        }

        let under_handler = handler_paths.iter().any(|hp| s.path.starts_with(hp) && s.path != *hp);

        // Special handling for provider selector: populate from presets
        if s.path == "llm.backends.__new__.provider" {
            let chat = omnish_llm::presets::chat_providers();
            let mut options: Vec<String> = Vec::with_capacity(chat.len());
            options.push("custom".to_string());
            for p in chat {
                if p != "custom" {
                    options.push(p.clone());
                }
            }

            let mut prefills: Vec<(String, Vec<(String, String)>)> = Vec::new();
            for opt in &options {
                let fields = if let Some(preset) = omnish_llm::presets::get_provider(opt) {
                    vec![
                        ("Name".to_string(), opt.clone()),
                        ("Backend type".to_string(), preset.backend_type.clone()),
                        ("Model".to_string(), preset.default_model.clone()),
                        ("Base URL".to_string(), preset.base_url.clone()),
                        ("Context window".to_string(), preset.context_window.to_string()),
                    ]
                } else {
                    vec![
                        ("Name".to_string(), String::new()),
                        ("Backend type".to_string(), String::new()),
                        ("Model".to_string(), String::new()),
                        ("Base URL".to_string(), String::new()),
                        ("Context window".to_string(), String::new()),
                    ]
                };
                prefills.push((opt.clone(), fields));
            }

            items.push(ConfigItem {
                path: s.path.clone(),
                label: s.label.clone(),
                kind: ConfigItemKind::Select { options, selected: 0 },
                prefills,
            });
            continue;
        }

        let kind = match s.kind.as_str() {
            "text" => {
                let value = if under_handler {
                    String::new()
                } else {
                    s.toml_key.as_ref()
                        .and_then(|k| resolve_value(&config_value, k))
                        .or_else(|| s.default.clone())
                        .unwrap_or_default()
                };
                ConfigItemKind::TextInput { value }
            }
            "select" => {
                let mut options = if let Some(ref opts) = s.options {
                    opts.clone()
                } else if let Some(ref from) = s.options_from {
                    resolve_options(&config_value, from)
                } else {
                    vec![]
                };
                if let Some(ref unset) = s.unset_option {
                    options.insert(0, unset.clone());
                }

                let current = if under_handler {
                    String::new()
                } else {
                    s.toml_key.as_ref()
                        .and_then(|k| resolve_value(&config_value, k))
                        .unwrap_or_default()
                };

                let selected = options.iter().position(|o| o == &current).unwrap_or_else(|| {
                    if !current.is_empty() {
                        options.push(current);
                        options.len() - 1
                    } else {
                        0
                    }
                });

                ConfigItemKind::Select { options, selected }
            }
            "toggle" => {
                let value = if under_handler {
                    s.default.as_deref().and_then(|v| v.parse().ok()).unwrap_or(false)
                } else {
                    s.toml_key.as_ref()
                        .and_then(|k| resolve_value(&config_value, k))
                        .or_else(|| s.default.clone())
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(false)
                };
                ConfigItemKind::Toggle { value }
            }
            "label" => ConfigItemKind::Label,
            _ => continue,
        };

        items.push(ConfigItem {
            path: s.path.clone(),
            label: s.label.clone(),
            kind,
            prefills: vec![],
        });

    }

    // Dynamic items: existing backends (sorted by name)
    let mut backend_names: Vec<&String> = config.llm.backends.keys().collect();
    backend_names.sort();
    for name in backend_names {
        let backend = &config.llm.backends[name];
        // Quote name if it contains dots so config_edit treats it as a single key segment
        let quoted = if name.contains('.') { format!("\"{}\"", name) } else { name.to_string() };
        let prefix = format!("llm.backends.{}", quoted);

        items.push(ConfigItem {
            path: format!("{}.backend_type", prefix),
            label: "Backend type".to_string(),
            kind: {
                let opts = vec!["anthropic".to_string(), "openai-compat".to_string()];
                let sel = opts.iter().position(|o| o == &backend.backend_type).unwrap_or(0);
                ConfigItemKind::Select { options: opts, selected: sel }
            },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}.model", prefix),
            label: "Model".to_string(),
            kind: ConfigItemKind::TextInput { value: backend.model.clone() },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}.api_key_cmd", prefix),
            label: "API key command".to_string(),
            kind: ConfigItemKind::TextInput {
                value: backend.api_key_cmd.clone().unwrap_or_default(),
            },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}.base_url", prefix),
            label: "Base URL".to_string(),
            kind: ConfigItemKind::TextInput {
                value: backend.base_url.clone().unwrap_or_default(),
            },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}.use_proxy", prefix),
            label: "Use proxy".to_string(),
            kind: ConfigItemKind::Toggle { value: backend.use_proxy },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}.context_window", prefix),
            label: "Context window".to_string(),
            kind: ConfigItemKind::TextInput {
                value: backend.context_window.map(|v| v.to_string()).unwrap_or_default(),
            },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}.supports_vision", prefix),
            label: "Accept images".to_string(),
            kind: ConfigItemKind::Toggle { value: backend.supports_vision.unwrap_or(true) },
            prefills: vec![],
        });
        items.push(ConfigItem {
            path: format!("{}._delete", prefix),
            label: "Delete".to_string(),
            kind: ConfigItemKind::Button { style: omnish_protocol::message::ButtonStyle::Destructive },
            prefills: vec![],
        });

        // Register as handler submenu so the Delete button works (form_mode).
        handlers.push(ConfigHandlerInfo {
            path: format!("llm.backends.{}", quoted),
            label: name.to_string(),
            handler: "edit_backend".to_string(),
        });
    }

    // Global sandbox rule forms are now generated client-side via the
    // _client:sandbox_rules placeholder (merged with local rules).
    // The daemon still handles edit_global_rule/add_global_rule RPCs.

    // Dynamic items: deploy targets per discovered client (TCP mode only).
    // The menu key is the deploy addr (e.g. `alice@box1`) so the same host
    // reached via different users renders as separate entries. The label
    // appends `[hostname]` when it differs from the deploy addr, giving
    // users a hint about which physical host is behind a given target.
    if tcp_mode {
        for (deploy_addr, hostname, _active) in clients {
            // Quote the segment when it contains '.' so config_edit treats
            // it as a single key segment (matches backend-name handling
            // above). '@' is safe as a bare segment character.
            let quoted = if deploy_addr.contains('.') {
                format!("\"{}\"", deploy_addr)
            } else {
                deploy_addr.clone()
            };
            let prefix = format!("general.clients.{}", quoted);

            let label_suffix = if hostname == deploy_addr {
                format!("[{}]", hostname)
            } else {
                format!("{} [{}]", deploy_addr, hostname)
            };
            let target_label = if hostname == deploy_addr {
                format!("client {}", hostname)
            } else {
                format!("client {} [{}]", deploy_addr, hostname)
            };

            items.push(ConfigItem {
                path: format!("{}._target", prefix),
                label: target_label,
                kind: ConfigItemKind::Label,
                prefills: vec![],
            });
            items.push(ConfigItem {
                path: format!("{}._submit", prefix),
                label: "Deploy".to_string(),
                kind: ConfigItemKind::Button { style: omnish_protocol::message::ButtonStyle::Default },
                prefills: vec![],
            });
            // Inline destructive button to drop the host from the persisted
            // clients_history index (e.g. after retiring a machine). Keyed
            // off the deploy_addr alone; if that addr maps to multiple
            // hostnames in history all of them are forgotten in one click.
            items.push(ConfigItem {
                path: format!("{}._forget", prefix),
                label: "Forget".to_string(),
                kind: ConfigItemKind::Button { style: omnish_protocol::message::ButtonStyle::Destructive },
                prefills: vec![],
            });

            handlers.push(ConfigHandlerInfo {
                path: prefix,
                label: label_suffix,
                handler: "deploy_client".to_string(),
            });
        }
    }

    (items, handlers)
}

/// Build read-only Hosts entries from currently online headless agents.
pub fn build_agent_items(agents: &[omnish_daemon::host_registry::HostAgent]) -> Vec<ConfigItem> {
    if agents.is_empty() {
        return vec![ConfigItem {
            path: "agent.hosts._none".to_string(),
            label: "No agents online".to_string(),
            kind: ConfigItemKind::Label,
            prefills: vec![],
        }];
    }
    agents
        .iter()
        .enumerate()
        .map(|(idx, agent)| ConfigItem {
            path: format!("agent.hosts.{}", idx),
            label: format!(
                "{}@{}  online  {}  {}",
                agent.user, agent.hostname, agent.platform, agent.version
            ),
            kind: ConfigItemKind::Label,
            prefills: vec![],
        })
        .collect()
}

/// Build plugin config items from plugin metadata.
fn build_plugin_items(
    config: &DaemonConfig,
    plugin_metas: &[omnish_daemon::plugin::PluginConfigMeta],
) -> Vec<ConfigItem> {
    let mut items = Vec::new();
    for meta in plugin_metas {
        let plugin_cfg = config.plugins.get(&meta.name);

        // Enabled toggle (default: true)
        let enabled = plugin_cfg
            .and_then(|cfg| cfg.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        items.push(ConfigItem {
            path: format!("plugins.{}.enabled", meta.name),
            label: "Enabled".to_string(),
            kind: ConfigItemKind::Toggle { value: enabled },
            prefills: Vec::new(),
        });

        // Config params declared in tool.json
        for param in &meta.config_params {
            let value = plugin_cfg
                .and_then(|cfg| cfg.get(&param.name))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            items.push(ConfigItem {
                path: format!("plugins.{}.{}", meta.name, param.name),
                label: param.label.clone(),
                kind: ConfigItemKind::TextInput { value },
                prefills: Vec::new(),
            });
        }
    }
    items
}

/// Serialize current global sandbox rules to JSON for the client data item.
/// Format: `[{"plugin":"bash","rules":["command starts_with glab"]}, ...]`
fn build_rules_json(plugins: &std::collections::HashMap<String, omnish_common::config::SandboxPluginConfig>) -> String {
    let entries: Vec<serde_json::Value> = plugins.iter()
        .filter(|(_, cfg)| !cfg.permit_rules.is_empty())
        .map(|(name, cfg)| serde_json::json!({ "plugin": name, "rules": cfg.permit_rules }))
        .collect();
    serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
}

/// Build a Data item containing tool names and their input_schema property names.
/// Format: `{"bash":["command","cwd",...],"grep":["pattern","path",...]}`
/// Only includes client-side tools (the ones that get sandboxed).
pub fn build_tool_params_item(
    tool_registry: &omnish_daemon::tool_registry::ToolRegistry,
) -> ConfigItem {
    let mut map = serde_json::Map::new();
    for def in tool_registry.all_defs() {
        if let Some(props) = def.input_schema.get("properties").and_then(|p| p.as_object()) {
            let params: Vec<serde_json::Value> = props.keys()
                .map(|k| serde_json::Value::String(k.clone()))
                .collect();
            map.insert(def.name, serde_json::Value::Array(params));
        }
    }
    ConfigItem {
        path: "sandbox.__tool_params_json".to_string(),
        label: String::new(),
        kind: ConfigItemKind::Data { value: serde_json::Value::Object(map).to_string() },
        prefills: vec![],
    }
}

// Global rule form generation has moved to the client side
// (sandbox_local_rule_items in chat_session.rs). The daemon still handles
// add_global_rule / edit_global_rule RPCs via apply_config_changes.

fn find_schema_item<'a>(schema: &'a [SchemaItem], path: &str) -> Option<&'a SchemaItem> {
    // A client may still have the pre-grouping menu open across an update.
    let path = match path {
        "tasks.house_keeping.enabled" => "tasks.built_in_tasks.house_keeping.enabled",
        "tasks.house_keeping.period" => "tasks.built_in_tasks.house_keeping.period",
        "tasks.hourly_summary.enabled" => "tasks.built_in_tasks.hourly_summary.enabled",
        "tasks.daily_summary.enabled" => "tasks.built_in_tasks.daily_notes.enabled",
        _ => path,
    };
    schema.iter().find(|s| s.path == path)
}

fn find_handler_for_path<'a>(schema: &'a [SchemaItem], path: &str) -> Option<&'a str> {
    schema.iter()
        .filter(|s| s.handler.is_some())
        .find(|s| path.starts_with(&s.path) && path != s.path)
        .and_then(|s| s.handler.as_deref())
}

/// `plugins.<name>.<key>`: the plugin toggles and parameters that
/// `build_config_items` generates from plugin metadata, written as-is.
fn plugin_param_path(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("plugins.")?;
    let segments = omnish_common::config_edit::split_key_path(rest);
    if segments.len() == 2 {
        Some((segments[0].clone(), segments[1].clone()))
    } else {
        None
    }
}

fn is_plugin_param_path(path: &str) -> bool {
    plugin_param_path(path).is_some()
}

/// Supported providers and the legacy default (used when provider is absent)
/// for provider-aware built-in plugins.
fn plugin_provider_policy(plugin: &str) -> Option<(&'static [&'static str], &'static str)> {
    match plugin {
        "web_search" => Some((&["deepseek", "brave"], "brave")),
        "web_fetch" => Some((&["deepseek", "jina"], "jina")),
        _ => None,
    }
}

fn read_plugin_config_value(config_path: &Path, plugin: &str, key: &str) -> Option<String> {
    let content = std::fs::read_to_string(config_path).ok()?;
    let doc: toml::Value = toml::from_str(&content).ok()?;
    doc.get("plugins")?
        .get(plugin)?
        .get(key)?
        .as_str()
        .map(str::to_string)
}

/// Resolve handlers for dynamically-generated config items (not in the TOML schema).
/// The client sends sandbox rule changes with well-known path prefixes.
fn resolve_dynamic_handler(path: &str) -> Option<String> {
    // Existing backend edit: llm.backends.<name>.<field> (not __new__)
    if let Some(rest) = path.strip_prefix("llm.backends.") {
        let segments = omnish_common::config_edit::split_key_path(rest);
        if segments.len() >= 2 && segments[0] != "__new__" {
            return Some("edit_backend".to_string());
        }
    }

    // Per-host deploy: general.clients.<host>.<field> (not __add__).
    if let Some(rest) = path.strip_prefix("general.clients.") {
        let segments = omnish_common::config_edit::split_key_path(rest);
        if segments.len() >= 2 && segments[0] != "__add__" {
            // The Forget button drops the host from the persisted clients
            // history; route to a separate handler so deploy_client doesn't
            // need to inspect the suffix.
            if segments.last().map(|s| s.as_str()) == Some("_forget") {
                return Some("forget_client".to_string());
            }
            return Some("deploy_client".to_string());
        }
    }

    if !path.starts_with("sandbox.rules.") {
        return None;
    }
    // sandbox.rules.__add__.<field> → add_global_rule
    if path.starts_with("sandbox.rules.__add__.") {
        return Some("add_global_rule".to_string());
    }
    // sandbox.rules.__edit__.<plugin>.<idx>.<field> → edit_global_rule:<plugin>:<idx>
    if let Some(rest) = path.strip_prefix("sandbox.rules.__edit__.") {
        // rest = "<plugin>.<idx>.<field>"
        let mut parts = rest.splitn(3, '.');
        let plugin = parts.next()?;
        let idx_str = parts.next()?;
        if idx_str.parse::<usize>().is_ok() {
            return Some(format!("edit_global_rule:{}:{}", plugin, idx_str));
        }
    }
    None
}

/// Side effects produced by `apply_config_changes` that the caller must
/// schedule after the TOML write succeeds. Handlers that intentionally do
/// not touch the TOML file report their work here instead.
#[derive(Default)]
pub struct ConfigSideEffects {
    /// `(target, handler_kind)` pairs from `add_client` / `deploy_client`
    /// handlers. The kind tags the resulting `NoticePush` so only the
    /// initiating client displays the outcome.
    pub deploy_targets: Vec<(String, &'static str)>,
    /// URLs or local paths from `install_plugin` handler submits.
    pub plugin_installs: Vec<String>,
    /// Deploy addresses to drop from the persisted clients-history index
    /// (Forget button). The caller invokes `SessionManager::forget_client_addr`.
    pub client_forgets: Vec<String>,
    /// Set when the save added or edited an LLM backend. The caller re-validates
    /// the backends and pushes a notice for any that fail to initialize, so a
    /// broken backend doesn't just silently disappear from `/model`.
    pub backends_changed: bool,
}

/// Follow TOML keys rather than menu labels (e.g. daily_summary maps to daily_notes).
pub fn changed_tasks(changes: &[ConfigChange]) -> anyhow::Result<std::collections::HashSet<String>> {
    let schema = parse_schema();
    let mut names = std::collections::HashSet::new();
    for change in changes {
        let Some(item) = find_schema_item(&schema, &change.path) else {
            continue;
        };
        let key = item.toml_key.as_deref().unwrap_or(&change.path);
        if let Some((name, field)) = key.strip_prefix("tasks.").and_then(|s| s.split_once('.')) {
            if field == "enabled" {
                change.value.parse::<bool>()?;
            }
            names.insert(name.to_string());
        }
    }
    Ok(names)
}

/// Apply config changes to daemon.toml. Returns side effects (deploys to
/// spawn, plugins to install) that must be scheduled by the caller.
/// Apply a batch of changes while holding the destination config lock.
#[allow(dead_code)]
pub fn apply_config_changes(config_path: &Path, changes: &[ConfigChange]) -> anyhow::Result<ConfigSideEffects> {
    let path = if config_path.try_exists()? {
        config_path.canonicalize()?
    } else {
        config_path.to_path_buf()
    };
    let _lock = omnish_common::config_edit::lock_config_file(&path)?;
    apply_config_changes_unlocked(&path, changes)
}

/// Apply changes to a caller-owned staged file. The caller must hold the
/// destination config file lock and validate/commit the staged result.
pub fn apply_config_changes_unlocked(config_path: &Path, changes: &[ConfigChange]) -> anyhow::Result<ConfigSideEffects> {
    let schema = parse_schema();

    let mut generic: Vec<&ConfigChange> = Vec::new();
    let mut handler_groups: std::collections::HashMap<String, Vec<&ConfigChange>> = std::collections::HashMap::new();

    for change in changes {
        if let Some(handler) = find_handler_for_path(&schema, &change.path) {
            handler_groups.entry(handler.to_string()).or_default().push(change);
        } else if let Some(handler) = resolve_dynamic_handler(&change.path) {
            handler_groups.entry(handler).or_default().push(change);
        } else {
            generic.push(change);
        }
    }

    // Reject paths that no menu item produces before writing anything. A
    // client whose display-path lookup missed used to send the translated
    // labels, which were written as raw keys: daemon.toml got a
    // `["通用"] "语言" = "English"` table from a zh menu.
    let mut plugin_keys_in_batch: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let mut normalized_plugin_providers: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut provider_switches: Vec<String> = Vec::new();

    for change in &generic {
        if find_schema_item(&schema, &change.path).is_none() && !is_plugin_param_path(&change.path) {
            anyhow::bail!("unknown config path: {}", change.path);
        }
        let Some((plugin, key)) = plugin_param_path(&change.path) else {
            continue;
        };
        plugin_keys_in_batch
            .entry(plugin.clone())
            .or_default()
            .insert(key.clone());
        if key != "provider" {
            continue;
        }
        let Some((supported, legacy_default)) = plugin_provider_policy(&plugin) else {
            continue;
        };
        let normalized = change.value.trim().to_lowercase();
        if !supported.contains(&normalized.as_str()) {
            anyhow::bail!(
                "unsupported provider '{}' for plugin '{}' (supported: {})",
                change.value,
                plugin,
                supported.join(", ")
            );
        }
        let old_raw = read_plugin_config_value(config_path, &plugin, "provider")
            .unwrap_or_default();
        let old_normalized = old_raw.trim().to_lowercase();
        let old_effective = if old_normalized.is_empty() {
            legacy_default.to_string()
        } else {
            old_normalized
        };
        if old_effective != normalized && !provider_switches.contains(&plugin) {
            provider_switches.push(plugin.clone());
        }
        normalized_plugin_providers.insert(change.path.clone(), normalized);
    }

    // Validate all ranged integers before writing so a bad later field cannot
    // leave an earlier field (e.g. provider) partially applied.
    for change in &generic {
        if let Some(item) = find_schema_item(&schema, &change.path) {
            if let Some(range) = item.int_range {
                parse_int_in_range(&change.value, range)
                    .map_err(|e| anyhow::anyhow!("{}: {}", item.label, e))?;
            }
        }
    }

    for change in &generic {
        let item = find_schema_item(&schema, &change.path);
        let toml_key = item.and_then(|s| s.toml_key.as_deref()).unwrap_or(&change.path);
        let effective_value = normalized_plugin_providers
            .get(&change.path)
            .map(String::as_str)
            .unwrap_or(&change.value);
        let kind = item.map(|s| s.kind.as_str()).unwrap_or_else(|| {
            if change.path.ends_with(".use_proxy")
                || (change.path.starts_with("plugins.") && change.path.ends_with(".enabled"))
            { "toggle" }
            else { "text" }
        });

        match kind {
            "label" => continue,
            "toggle" => {
                let bool_val: bool = change.value.parse().unwrap_or(false);
                omnish_common::config_edit::set_toml_value_nested_bool(config_path, toml_key, bool_val)?;
            }
            "select"
                if item.and_then(|s| s.unset_option.as_deref())
                    == Some(change.value.as_str()) =>
            {
                omnish_common::config_edit::remove_toml_key_optional_unlocked(config_path, toml_key)?;
            }
            _ => match item.and_then(|s| s.int_range) {
                Some(range) => {
                    let label = item.map(|s| s.label.as_str()).unwrap_or(&change.path);
                    let n = parse_int_in_range(&change.value, range)
                        .map_err(|e| anyhow::anyhow!("{}: {}", label, e))?;
                    omnish_common::config_edit::set_toml_value_nested_int(config_path, toml_key, n)?;
                }
                None => {
                    omnish_common::config_edit::set_toml_value_nested(config_path, toml_key, effective_value)?;
                }
            },
        }
    }

    // Switching provider must not keep the previous provider's key or custom
    // endpoint. Keys explicitly supplied in the same batch are left intact.
    for plugin in &provider_switches {
        for key in ["api_key", "base_url"] {
            let explicitly_set = plugin_keys_in_batch
                .get(plugin)
                .map(|keys| keys.contains(key))
                .unwrap_or(false);
            if !explicitly_set {
                let path = format!("plugins.{}.{}", plugin, key);
                omnish_common::config_edit::remove_toml_key_optional_unlocked(config_path, &path)?;
            }
        }
    }

    let mut effects = ConfigSideEffects::default();

    for (handler, changes) in &handler_groups {
        if handler == "edit_backend" {
            handle_edit_backend(config_path, changes)?;
        } else if handler == "add_backend" {
            handle_add_backend(config_path, changes)?;
        } else if handler == "add_global_rule" {
            handle_add_global_rule(config_path, changes)?;
        } else if handler == "add_client" {
            if let Some(target) = handle_add_client(changes)? {
                effects.deploy_targets.push((target, "add_client"));
            }
        } else if handler == "deploy_client" {
            if let Some(target) = handle_deploy_client(changes)? {
                effects.deploy_targets.push((target, "deploy_client"));
            }
        } else if handler == "forget_client" {
            if let Some(addr) = handle_forget_client(changes)? {
                effects.client_forgets.push(addr);
            }
        } else if handler == "install_plugin" {
            if let Some(url) = handle_install_plugin(changes)? {
                effects.plugin_installs.push(url);
            }
        } else if let Some(rest) = handler.strip_prefix("edit_global_rule:") {
            // handler format: "edit_global_rule:<plugin>:<index>"
            let colon = rest.rfind(':').ok_or_else(|| anyhow::anyhow!("malformed handler: {}", handler))?;
            let plugin = &rest[..colon];
            let idx: usize = rest[colon+1..].parse()
                .map_err(|_| anyhow::anyhow!("invalid index in handler: {}", handler))?;
            handle_edit_global_rule(config_path, plugin, idx, changes)?;
        } else {
            anyhow::bail!("unknown handler: {}", handler);
        }
    }

    // A backend was added or edited via its form handler, or its fields were
    // changed through the generic path (edit_backend handles most, but flag
    // defensively on any llm.backends.* change).
    if handler_groups.contains_key("add_backend")
        || handler_groups.contains_key("edit_backend")
        || changes.iter().any(|c| c.path.starts_with("llm.backends."))
    {
        effects.backends_changed = true;
    }

    Ok(effects)
}

/// Manual `Add client` form. The submit (Deploy) button triggers the deploy;
/// exiting the form with ESC (no `._submit` press) is a no-op. Accepts either
/// `host` or `user@host`; when user is omitted ssh falls back to its own
/// defaults (ssh_config / $USER).
fn handle_add_client(changes: &[&ConfigChange]) -> anyhow::Result<Option<String>> {
    let submit = changes.iter().find(|c| c.path.ends_with("._submit"))
        .map(|c| c.value == "true").unwrap_or(false);
    if !submit {
        return Ok(None);
    }
    let target = changes.iter().find(|c| c.path.ends_with(".target"))
        .map(|c| c.value.trim().to_string()).unwrap_or_default();
    if target.is_empty() {
        anyhow::bail!("Add client: target is required");
    }
    match omnish_daemon::deploy::parse_target(&target) {
        Some(t) => Ok(Some(t)),
        None => anyhow::bail!("Add client: invalid target (expected host or user@host)"),
    }
}

/// Per-client `Deploy` submit button. Derives the deploy address from the
/// change path (see `build_config_items` for how it's encoded) and passes
/// it to ssh. The segment is the original ssh target the client reported
/// under `attrs["client_addr"]`, falling back to hostname for legacy
/// clients that don't yet ship the `ClientAddrProbe`.
fn handle_deploy_client(changes: &[&ConfigChange]) -> anyhow::Result<Option<String>> {
    let submit = changes.iter().find(|c| c.path.ends_with("._submit"))
        .map(|c| c.value == "true").unwrap_or(false);
    if !submit {
        return Ok(None);
    }
    let deploy_addr = changes.iter().find_map(|c| {
        let rest = c.path.strip_prefix("general.clients.")?;
        let segments = omnish_common::config_edit::split_key_path(rest);
        if segments.len() >= 2 && segments[0] != "__add__" {
            Some(segments[0].clone())
        } else {
            None
        }
    }).ok_or_else(|| anyhow::anyhow!("deploy_client: cannot determine target"))?;

    match omnish_daemon::deploy::parse_target(&deploy_addr) {
        Some(t) => Ok(Some(t)),
        None => anyhow::bail!("deploy_client: invalid target"),
    }
}

/// Per-client `Forget` button. Returns the deploy address whose history
/// entry should be removed; the caller hands it to
/// `SessionManager::forget_client_addr`. The path encodes only the addr,
/// so all hostnames recorded under that addr are forgotten in one click.
fn handle_forget_client(changes: &[&ConfigChange]) -> anyhow::Result<Option<String>> {
    let pressed = changes.iter().find(|c| c.path.ends_with("._forget"))
        .map(|c| c.value == "true").unwrap_or(false);
    if !pressed {
        return Ok(None);
    }
    let deploy_addr = changes.iter().find_map(|c| {
        let rest = c.path.strip_prefix("general.clients.")?;
        let segments = omnish_common::config_edit::split_key_path(rest);
        if segments.len() >= 2 && segments[0] != "__add__" {
            Some(segments[0].clone())
        } else {
            None
        }
    }).ok_or_else(|| anyhow::anyhow!("forget_client: cannot determine target"))?;
    Ok(Some(deploy_addr))
}

/// `Install plugin` submit button (see `plugin_install.rs`). Returns the URL
/// or local path the caller should hand to `spawn_install_plugin`. The
/// daemon does the fetch/extract/merge asynchronously and reports via
/// NoticePush.
fn handle_install_plugin(changes: &[&ConfigChange]) -> anyhow::Result<Option<String>> {
    let submit = changes.iter().find(|c| c.path.ends_with("._submit"))
        .map(|c| c.value == "true").unwrap_or(false);
    if !submit {
        return Ok(None);
    }
    let url = changes.iter().find(|c| c.path.ends_with(".url"))
        .map(|c| c.value.trim().to_string()).unwrap_or_default();
    if url.is_empty() {
        anyhow::bail!("Install plugin: URL or local path is required");
    }
    Ok(Some(url))
}

fn handle_add_global_rule(config_path: &Path, changes: &[&ConfigChange]) -> anyhow::Result<()> {
    let plugin = changes.iter().find(|c| c.path.ends_with(".plugin"))
        .map(|c| c.value.as_str()).unwrap_or("").trim().to_string();
    let field = changes.iter().find(|c| c.path.ends_with(".field"))
        .map(|c| c.value.as_str()).unwrap_or("").trim().to_string();
    let operator = changes.iter().find(|c| c.path.ends_with(".operator"))
        .map(|c| c.value.as_str()).unwrap_or("starts_with").trim().to_string();
    let operator = if operator.is_empty() { "starts_with".to_string() } else { operator };
    let value = changes.iter().find(|c| c.path.ends_with(".value"))
        .map(|c| c.value.as_str()).unwrap_or("").trim().to_string();

    if plugin.is_empty() { anyhow::bail!("add_global_rule: plugin is required"); }
    if field.is_empty()  { anyhow::bail!("add_global_rule: field is required"); }
    if value.is_empty()  { anyhow::bail!("add_global_rule: pattern is required"); }

    let rule = format!("{} {} {}", field, operator, value);
    let array_key = format!("sandbox.plugins.{}.permit_rules", plugin);
    omnish_common::config_edit::append_to_toml_array_unlocked(config_path, &array_key, &rule)?;
    Ok(())
}

fn handle_edit_global_rule(
    config_path: &Path,
    plugin: &str,
    idx: usize,
    changes: &[&ConfigChange],
) -> anyhow::Result<()> {
    let delete = changes.iter().find(|c| c.path.ends_with("._delete"))
        .map(|c| c.value == "true").unwrap_or(false);
    let array_key = format!("sandbox.plugins.{}.permit_rules", plugin);

    if delete {
        omnish_common::config_edit::remove_from_toml_array_unlocked(config_path, &array_key, idx)?;
        return Ok(());
    }

    let field = changes.iter().find(|c| c.path.ends_with(".field"))
        .map(|c| c.value.as_str()).unwrap_or("").trim().to_string();
    let operator = changes.iter().find(|c| c.path.ends_with(".operator"))
        .map(|c| c.value.as_str()).unwrap_or("starts_with").trim().to_string();
    let operator = if operator.is_empty() { "starts_with".to_string() } else { operator };
    let value = changes.iter().find(|c| c.path.ends_with(".value"))
        .map(|c| c.value.as_str()).unwrap_or("").trim().to_string();

    if field.is_empty() { anyhow::bail!("edit_global_rule: field is required"); }
    if value.is_empty() { anyhow::bail!("edit_global_rule: pattern is required"); }

    let rule = format!("{} {} {}", field, operator, value);
    omnish_common::config_edit::replace_in_toml_array_unlocked(config_path, &array_key, idx, &rule)?;
    Ok(())
}

/// Parse a text field declared with `int_range = [min, max]`.
fn parse_int_in_range(value: &str, [min, max]: [i64; 2]) -> Result<i64, String> {
    match value.trim().parse::<i64>() {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(format!("must be an integer from {} to {}", min, max)),
    }
}

fn handle_edit_backend(config_path: &Path, changes: &[&ConfigChange]) -> anyhow::Result<()> {
    // Detect backend name from any change path: llm.backends.<name>.<field>
    let backend_path = changes.iter()
        .find_map(|c| {
            let rest = c.path.strip_prefix("llm.backends.")?;
            // rest = "<name>.<field>" - find the name (may be quoted)
            let segments = omnish_common::config_edit::split_key_path(rest);
            if segments.len() >= 2 {
                let name = &segments[0];
                let quoted = if name.contains('.') { format!("\"{}\"", name) } else { name.clone() };
                Some(format!("llm.backends.{}", quoted))
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow::anyhow!("edit_backend: cannot determine backend name"))?;

    let delete = changes.iter()
        .find(|c| c.path.ends_with("._delete"))
        .map(|c| c.value == "true")
        .unwrap_or(false);

    if delete {
        omnish_common::config_edit::remove_toml_table_unlocked(config_path, &backend_path)?;
        return Ok(());
    }

    // Apply field changes normally
    for change in changes {
        if change.path.ends_with("._delete") {
            continue;
        }
        let field = change.path.rsplit('.').next().unwrap_or("");
        if field.is_empty() {
            continue;
        }
        let toml_key = &change.path;
        if field == "use_proxy" || field == "supports_vision" {
            let bool_val: bool = change.value.parse().unwrap_or(false);
            omnish_common::config_edit::set_toml_value_nested_bool(config_path, toml_key, bool_val)?;
        } else if field == "api_key_cmd" {
            // Same forgiveness as the add form: a bare key pasted here is
            // wrapped in `echo` so it doesn't get executed as a command.
            let cmd_value = api_key_to_cmd(&change.value);
            omnish_common::config_edit::set_toml_value_nested(config_path, toml_key, &cmd_value)?;
        } else if field == "context_window" {
            if let Ok(int_val) = change.value.parse::<i64>() {
                omnish_common::config_edit::set_toml_value_nested_int(config_path, toml_key, int_val)?;
            } else if change.value.is_empty() {
                // Empty context_window: remove the key
                continue;
            }
        } else {
            omnish_common::config_edit::set_toml_value_nested(config_path, toml_key, &change.value)?;
        }
    }
    Ok(())
}

/// Normalize an API-key form field into an `api_key_cmd` value.
///
/// `api_key_cmd` is run as a shell command and its stdout is used as the key,
/// so a literal key pasted here (e.g. `sk-abc`) would be executed as a command,
/// fail, and the backend would silently vanish from `/model`. To make the menu
/// forgiving we wrap a bare token (no whitespace) as `echo <key>`, while values
/// that contain whitespace are assumed to already be a command (`pass show x`,
/// `echo y`, `cat /path`) and kept verbatim. This is idempotent for values
/// already of the form `echo <key>`.
fn api_key_to_cmd(value: &str) -> String {
    let v = value.trim();
    if !v.is_empty() && !v.contains(char::is_whitespace) {
        format!("echo {}", v)
    } else {
        v.to_string()
    }
}

fn handle_add_backend(config_path: &Path, changes: &[&ConfigChange]) -> anyhow::Result<()> {
    let name = changes.iter()
        .find(|c| c.path.ends_with(".name"))
        .map(|c| c.value.as_str())
        .ok_or_else(|| anyhow::anyhow!("add_backend: name field is required"))?;

    if name.is_empty() {
        anyhow::bail!("add_backend: name cannot be empty");
    }

    // Quote backend name if it contains dots (e.g. "gemini-3.1" → "\"gemini-3.1\"")
    // so config_edit's split_key_path treats it as a single segment.
    let quoted_name = if name.contains('.') {
        format!("\"{}\"", name)
    } else {
        name.to_string()
    };

    for change in changes {
        if change.path.ends_with(".name") || change.path.ends_with(".provider") {
            continue;
        }
        let field = change.path.rsplit('.').next().unwrap_or("");
        if field.is_empty() {
            continue;
        }
        // Convert plain api_key input to api_key_cmd = "echo <key>"
        if field == "api_key" {
            if !change.value.trim().is_empty() {
                let toml_key = format!("llm.backends.{}.api_key_cmd", quoted_name);
                let cmd_value = api_key_to_cmd(&change.value);
                omnish_common::config_edit::set_toml_value_nested(config_path, &toml_key, &cmd_value)?;
            }
            continue;
        }
        let toml_key = format!("llm.backends.{}.{}", quoted_name, field);
        if field == "use_proxy" || field == "supports_vision" {
            let bool_val: bool = change.value.parse().unwrap_or(false);
            omnish_common::config_edit::set_toml_value_nested_bool(config_path, &toml_key, bool_val)?;
        } else if field == "context_window" {
            if let Ok(int_val) = change.value.parse::<i64>() {
                omnish_common::config_edit::set_toml_value_nested_int(config_path, &toml_key, int_val)?;
            }
        } else {
            omnish_common::config_edit::set_toml_value_nested(config_path, &toml_key, &change.value)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnish_common::config::DaemonConfig;
    use omnish_protocol::message::ConfigChange;

    fn tmp_cfg(contents: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("omnish_cfg_{}_{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.toml");
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn rand_suffix() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    #[test]
    fn test_api_key_to_cmd_wraps_bare_token() {
        assert_eq!(api_key_to_cmd("sk-abc123"), "echo sk-abc123");
        // base64-ish keys with /+= but no space are still bare tokens.
        assert_eq!(api_key_to_cmd("ab/cd+ef=="), "echo ab/cd+ef==");
        assert_eq!(api_key_to_cmd("  sk-trim  "), "echo sk-trim");
    }

    #[test]
    fn test_api_key_to_cmd_keeps_commands() {
        assert_eq!(api_key_to_cmd("echo sk-abc"), "echo sk-abc");
        assert_eq!(api_key_to_cmd("pass show claude"), "pass show claude");
        assert_eq!(api_key_to_cmd("cat /home/me/.key"), "cat /home/me/.key");
        assert_eq!(api_key_to_cmd(""), "");
    }

    #[test]
    fn test_add_backend_wraps_plain_key() {
        let cfg = tmp_cfg("[llm]\ndefault = \"claude\"\n");
        let changes = vec![
            ConfigChange { path: "llm.backends.__new__.name".into(), value: "mygpt".into() },
            ConfigChange { path: "llm.backends.__new__.backend_type".into(), value: "openai-compat".into() },
            ConfigChange { path: "llm.backends.__new__.model".into(), value: "gpt-4o".into() },
            ConfigChange { path: "llm.backends.__new__.api_key".into(), value: "sk-rawkey".into() },
        ];
        let effects = apply_config_changes(&cfg, &changes).unwrap();
        assert!(effects.backends_changed);
        let out = std::fs::read_to_string(&cfg).unwrap();
        assert!(out.contains("api_key_cmd = \"echo sk-rawkey\""), "got:\n{}", out);
    }

    #[test]
    fn test_edit_backend_wraps_plain_key() {
        // Existing backend whose api_key_cmd is a literal key (the bug case).
        let cfg = tmp_cfg(
            "[llm]\ndefault = \"claude\"\n\n[llm.backends.gpt]\nbackend_type = \"openai-compat\"\nmodel = \"gpt-4o\"\napi_key_cmd = \"old\"\n",
        );
        let changes = vec![
            ConfigChange { path: "llm.backends.gpt.api_key_cmd".into(), value: "sk-newrawkey".into() },
        ];
        let effects = apply_config_changes(&cfg, &changes).unwrap();
        assert!(effects.backends_changed);
        let out = std::fs::read_to_string(&cfg).unwrap();
        assert!(out.contains("api_key_cmd = \"echo sk-newrawkey\""), "got:\n{}", out);
    }

    #[test]
    fn test_edit_backend_keeps_command() {
        let cfg = tmp_cfg(
            "[llm]\ndefault = \"claude\"\n\n[llm.backends.gpt]\nbackend_type = \"openai-compat\"\nmodel = \"gpt-4o\"\napi_key_cmd = \"old\"\n",
        );
        let changes = vec![
            ConfigChange { path: "llm.backends.gpt.api_key_cmd".into(), value: "pass show gpt".into() },
        ];
        apply_config_changes(&cfg, &changes).unwrap();
        let out = std::fs::read_to_string(&cfg).unwrap();
        assert!(out.contains("api_key_cmd = \"pass show gpt\""), "got:\n{}", out);
    }

    #[test]
    fn test_parse_schema() {
        let schema = parse_schema();
        assert!(!schema.is_empty());
        assert!(schema.iter().any(|s| s.path == "general.proxy.http_proxy"));
        assert!(schema.iter().any(|s| s.path == "general.hotkeys.command_prefix"));
        assert!(schema.iter().any(|s| s.path == "llm.use_cases.completion"));
        assert!(schema.iter().any(|s| s.path == "llm.use_cases.task"));
        assert!(schema.iter().any(|s| s.path == "llm.backends.__new__" && s.handler.is_some()));
        assert!(schema.iter().any(|s| s.path == "tasks.built_in_tasks.hourly_summary.enabled"));
        assert!(schema.iter().any(|s| s.path == "tasks.built_in_tasks.daily_notes.enabled"));
    }

    #[test]
    fn test_task_backend_select_follows_global_default() {
        let path = tmp_cfg(
            r#"[llm]
default = "z-default"

[llm.backends.a-model]
backend_type = "openai-compat"
model = "m"
api_key_cmd = "echo k"
base_url = "http://example.com/v1"

[llm.backends.z-default]
backend_type = "openai-compat"
model = "m"
api_key_cmd = "echo k"
base_url = "http://example.com/v1"
"#,
        );
        let read_config = || {
            let content = std::fs::read_to_string(&path).unwrap();
            toml::from_str::<DaemonConfig>(&content).unwrap()
        };
        let select_state = |config: &DaemonConfig| {
            let (items, _) = build_config_items(config, &[], &[]);
            let item = items
                .iter()
                .find(|i| i.path == "llm.use_cases.task")
                .expect("task backend item");
            match &item.kind {
                ConfigItemKind::Select { options, selected } => {
                    (options.clone(), *selected)
                }
                _ => panic!("expected select"),
            }
        };

        let (options, selected) = select_state(&read_config());
        assert_eq!(options[0], "Follow global default");
        assert_eq!(selected, 0);

        apply_config_changes(
            &path,
            &[ConfigChange {
                path: "llm.use_cases.task".into(),
                value: "a-model".into(),
            }],
        )
        .unwrap();
        let config = read_config();
        assert_eq!(config.llm.use_cases.get("task").map(String::as_str), Some("a-model"));
        let (options, selected) = select_state(&config);
        assert_eq!(selected, options.iter().position(|o| o == "a-model").unwrap());

        apply_config_changes(
            &path,
            &[ConfigChange {
                path: "llm.use_cases.task".into(),
                value: "Follow global default".into(),
            }],
        )
        .unwrap();
        let config = read_config();
        assert!(!config.llm.use_cases.contains_key("task"));
        let (_, selected) = select_state(&config);
        assert_eq!(selected, 0);

        // Restoring inheritance is idempotent and follows a changed default.
        apply_config_changes(
            &path,
            &[ConfigChange {
                path: "llm.use_cases.task".into(),
                value: "Follow global default".into(),
            }],
        )
        .unwrap();
        omnish_common::config_edit::set_toml_value_nested(&path, "llm.default", "a-model").unwrap();
        let config = read_config();
        assert_eq!(config.llm.default, "a-model");
        assert!(!config.llm.use_cases.contains_key("task"));
        let (_, selected) = select_state(&config);
        assert_eq!(selected, 0);
    }

    #[test]
    fn test_resolve_value_top_level() {
        let mut config = DaemonConfig::default();
        config.proxy = omnish_common::config::ProxyConfig {
            http_proxy: Some("http://proxy:8080".to_string()),
            ..Default::default()
        };
        let val = toml::Value::try_from(&config).unwrap();
        assert_eq!(resolve_value(&val, "proxy.http_proxy"), Some("http://proxy:8080".to_string()));
    }

    #[test]
    fn test_resolve_value_nested() {
        let config = DaemonConfig::default();
        let val = toml::Value::try_from(&config).unwrap();
        assert_eq!(resolve_value(&val, "llm.default"), Some("claude".to_string()));
    }

    #[test]
    fn test_resolve_options_from_backends() {
        let mut config = DaemonConfig::default();
        config.llm.backends.insert("claude".to_string(), omnish_common::config::LlmBackendConfig {
            backend_type: "anthropic".to_string(),
            model: "claude-sonnet-4-5-20250929".to_string(),
            api_key_cmd: None,
            base_url: None,
            use_proxy: false,
            context_window: None,
            max_content_chars: None,
            supports_vision: None,
        });
        config.llm.backends.insert("openai".to_string(), omnish_common::config::LlmBackendConfig {
            backend_type: "openai-compat".to_string(),
            model: "gpt-4o".to_string(),
            api_key_cmd: None,
            base_url: Some("https://api.openai.com".to_string()),
            use_proxy: false,
            context_window: None,
            max_content_chars: None,
            supports_vision: None,
        });
        let val = toml::Value::try_from(&config).unwrap();
        let options = resolve_options(&val, "llm.backends");
        assert_eq!(options.len(), 2);
        assert!(options.contains(&"claude".to_string()));
        assert!(options.contains(&"openai".to_string()));
    }

    #[test]
    fn test_build_agent_items_lists_online_agents() {
        let empty = build_agent_items(&[]);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].path, "agent.hosts._none");

        let agents = vec![omnish_daemon::host_registry::HostAgent {
            conn_id: 1,
            user: "huan".to_string(),
            hostname: "MBProM4HF-3.local".to_string(),
            client_addr: None,
            platform: "macos".to_string(),
            os_version: "27".to_string(),
            version: "0.9.5".to_string(),
            capabilities: vec![],
            last_seen_ms: 0,
        }];
        let items = build_agent_items(&agents);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, "agent.hosts.0");
        match &items[0].kind {
            ConfigItemKind::Label => {}
            _ => panic!("expected Label"),
        }
        assert!(items[0].label.contains("huan@MBProM4HF-3.local"));
    }

    #[test]
    fn test_build_config_items_includes_leaf_items() {
        let config = DaemonConfig::default();
        let (items, _handlers) = build_config_items(&config, &[], &[]);
        assert!(items.iter().any(|i| i.path == "general.proxy.http_proxy"));
        assert!(items.iter().any(|i| i.path == "general.hotkeys.command_prefix"));
        assert!(items.iter().any(|i| i.path == "llm.use_cases.completion"));
        assert!(items.iter().any(|i| i.path == "llm.use_cases.task"));
        assert!(items.iter().any(|i| i.path == "llm.backends.__new__.name"));
        assert!(items.iter().any(|i| i.path == "tasks.built_in_tasks.hourly_summary.enabled"));
        assert!(items.iter().any(|i| i.path == "tasks.built_in_tasks.daily_notes.enabled"));
    }

    #[test]
    fn test_build_config_items_returns_handlers() {
        let config = DaemonConfig::default();
        let (_items, handlers) = build_config_items(&config, &[], &[]);
        // Label-only submenus (llm, shell_completion, sandbox, llm.auto_compact,
        // agent, agent.this_host, agent.hosts) + dynamic placeholder (plugins) +
        // handler submenus (add_backend, install_plugin).
        // Note: add_global_rule is now generated client-side
        assert_eq!(handlers.len(), 10);
        let llm = handlers.iter().find(|h| h.path == "llm").unwrap();
        assert_eq!(llm.label, "LLM");
        assert_eq!(llm.handler, "");
        let add = handlers.iter().find(|h| h.path == "llm.backends.__new__").unwrap();
        assert_eq!(add.handler, "add_backend");
        assert_eq!(add.label, "Add backend");
        let install = handlers.iter().find(|h| h.path == "plugins.__install__").unwrap();
        assert_eq!(install.handler, "install_plugin");
        assert_eq!(install.label, "Install plugin");
    }

    fn item<'a>(items: &'a [ConfigItem], path: &str) -> &'a ConfigItemKind {
        &items.iter().find(|i| i.path == path).unwrap_or_else(|| panic!("no item {path}")).kind
    }

    #[test]
    fn test_auto_compact_items_show_defaults_and_values() {
        let config = DaemonConfig::default();
        let (items, handlers) = build_config_items(&config, &[], &[]);
        assert!(handlers.iter().any(|h| h.path == "llm.auto_compact" && h.label == "Auto compact"));
        assert!(matches!(item(&items, "llm.auto_compact.enabled"), ConfigItemKind::Toggle { value: true }));
        match item(&items, "llm.auto_compact.threshold") {
            ConfigItemKind::TextInput { value } => assert_eq!(value, "90"),
            _ => panic!("expected TextInput"),
        }

        let mut config = DaemonConfig::default();
        config.llm.auto_compact = false;
        config.llm.auto_compact_percent = 85;
        let (items, _) = build_config_items(&config, &[], &[]);
        assert!(matches!(item(&items, "llm.auto_compact.enabled"), ConfigItemKind::Toggle { value: false }));
        match item(&items, "llm.auto_compact.threshold") {
            ConfigItemKind::TextInput { value } => assert_eq!(value, "85"),
            _ => panic!("expected TextInput"),
        }
    }

    /// A path no menu item produces is rejected without touching the file:
    /// a zh client once sent its translated labels and daemon.toml got a
    /// `["通用"] "语言" = "English"` table.
    #[test]
    fn test_unknown_path_rejected() {
        let cfg = tmp_cfg("[client]\nlanguage = \"zh\"\n");
        let before = std::fs::read_to_string(&cfg).unwrap();
        let err = match apply_config_changes(&cfg, &[ConfigChange { path: "通用.语言".into(), value: "English".into() }]) {
            Err(e) => e,
            Ok(_) => panic!("unknown path was accepted"),
        };
        assert!(err.to_string().contains("unknown config path: 通用.语言"), "{err}");
        // A valid change in the same batch is not applied either.
        assert!(apply_config_changes(&cfg, &[
            ConfigChange { path: "general.language".into(), value: "en".into() },
            ConfigChange { path: "no.such.key".into(), value: "x".into() },
        ]).is_err());
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);

        // Schema paths and plugin parameters still go through.
        apply_config_changes(&cfg, &[
            ConfigChange { path: "general.language".into(), value: "en".into() },
            ConfigChange { path: "plugins.web.max_results".into(), value: "5".into() },
        ]).unwrap();
        let out = std::fs::read_to_string(&cfg).unwrap();
        assert!(out.contains("language = \"en\""), "got:\n{}", out);
        assert!(out.contains("max_results = \"5\""), "got:\n{}", out);
        assert!(is_plugin_param_path("plugins.web.enabled"));
        assert!(!is_plugin_param_path("plugins.web"));
        assert!(!is_plugin_param_path("plugins.web.a.b"));
    }

    #[test]
    fn test_auto_compact_changes_written_and_validated() {
        let cfg = tmp_cfg("[llm]\ndefault = \"claude\"\n");
        let set = |path: &str, value: &str| {
            apply_config_changes(&cfg, &[ConfigChange { path: path.into(), value: value.into() }])
        };
        set("llm.auto_compact.enabled", "false").unwrap();
        set("llm.auto_compact.threshold", " 85 ").unwrap();
        let out = std::fs::read_to_string(&cfg).unwrap();
        assert!(out.contains("auto_compact = false"), "got:\n{}", out);
        assert!(out.contains("auto_compact_percent = 85"), "written as an integer, got:\n{}", out);
        let parsed: DaemonConfig = toml::from_str(&out).unwrap();
        assert!(!parsed.llm.auto_compact);
        assert_eq!(parsed.llm.auto_compact_percent, 85);

        for bad in ["79", "96", "abc", ""] {
            let err = set("llm.auto_compact.threshold", bad).err().expect("rejected").to_string();
            assert!(err.contains("80 to 95"), "{bad}: {err}");
        }
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), out, "rejected values are not written");
        set("llm.auto_compact.threshold", "80").unwrap();
        set("llm.auto_compact.threshold", "95").unwrap();
    }

    #[test]
    fn test_supports_vision_items_and_writes() {
        let mut config = DaemonConfig::default();
        let mut backend = omnish_common::config::LlmBackendConfig {
            backend_type: "anthropic".to_string(),
            model: "m".to_string(),
            api_key_cmd: None,
            base_url: None,
            use_proxy: false,
            context_window: None,
            max_content_chars: None,
            supports_vision: None,
        };
        config.llm.backends.insert("a".to_string(), backend.clone());
        backend.supports_vision = Some(false);
        config.llm.backends.insert("b".to_string(), backend);
        let (items, _) = build_config_items(&config, &[], &[]);
        assert!(matches!(item(&items, "llm.backends.a.supports_vision"), ConfigItemKind::Toggle { value: true }));
        assert!(matches!(item(&items, "llm.backends.b.supports_vision"), ConfigItemKind::Toggle { value: false }));
        // The add form starts with images accepted (schema default).
        assert!(matches!(item(&items, "llm.backends.__new__.supports_vision"), ConfigItemKind::Toggle { value: true }));
        assert!(matches!(item(&items, "llm.backends.__new__.use_proxy"), ConfigItemKind::Toggle { value: false }));

        let cfg = tmp_cfg("[llm.backends.a]\nbackend_type = \"anthropic\"\nmodel = \"m\"\n");
        apply_config_changes(&cfg, &[ConfigChange { path: "llm.backends.a.supports_vision".into(), value: "false".into() }]).unwrap();
        apply_config_changes(&cfg, &[
            ConfigChange { path: "llm.backends.__new__.name".into(), value: "n".into() },
            ConfigChange { path: "llm.backends.__new__.model".into(), value: "m".into() },
            ConfigChange { path: "llm.backends.__new__.supports_vision".into(), value: "false".into() },
        ]).unwrap();
        let parsed: DaemonConfig = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed.llm.backends["a"].supports_vision, Some(false));
        assert_eq!(parsed.llm.backends["n"].supports_vision, Some(false));
    }

    #[test]
    fn test_build_config_items_generates_existing_backend_items() {
        let mut config = DaemonConfig::default();
        config.llm.backends.insert("claude".to_string(), omnish_common::config::LlmBackendConfig {
            backend_type: "anthropic".to_string(),
            model: "claude-sonnet-4-5-20250929".to_string(),
            api_key_cmd: Some("pass show claude-key".to_string()),
            base_url: None,
            use_proxy: false,
            context_window: None,
            max_content_chars: None,
            supports_vision: None,
        });
        let (items, handlers) = build_config_items(&config, &[], &[]);
        assert!(items.iter().any(|i| i.path == "llm.backends.claude.backend_type"));
        assert!(items.iter().any(|i| i.path == "llm.backends.claude.model"));
        assert!(items.iter().any(|i| i.path == "llm.backends.claude.api_key_cmd"));
        assert!(items.iter().any(|i| i.path == "llm.backends.claude._delete" && i.label == "Delete"));
        let model_item = items.iter().find(|i| i.path == "llm.backends.claude.model").unwrap();
        match &model_item.kind {
            ConfigItemKind::TextInput { value } => assert_eq!(value, "claude-sonnet-4-5-20250929"),
            _ => panic!("expected TextInput"),
        }
        let edit_handler = handlers.iter().find(|h| h.path == "llm.backends.claude").unwrap();
        assert_eq!(edit_handler.handler, "edit_backend");
    }

    #[test]
    fn test_build_config_items_generates_plugin_items() {
        let config = DaemonConfig::default();
        let metas = vec![omnish_daemon::plugin::PluginConfigMeta {
            name: "web_search".to_string(),
            config_params: vec![omnish_daemon::plugin::ConfigParam {
                name: "api_key".to_string(),
                label: "API key".to_string(),
                kind: "text".to_string(),
            }],
        }];
        let (items, _handlers) = build_config_items(&config, &metas, &[]);

        // Enabled toggle
        let toggle = items.iter().find(|i| i.path == "plugins.web_search.enabled").unwrap();
        match &toggle.kind {
            ConfigItemKind::Toggle { value } => assert!(value, "default should be enabled"),
            _ => panic!("expected Toggle"),
        }

        // API key text input
        let api_key = items.iter().find(|i| i.path == "plugins.web_search.api_key").unwrap();
        match &api_key.kind {
            ConfigItemKind::TextInput { value } => assert_eq!(value, ""),
            _ => panic!("expected TextInput"),
        }
    }

    #[test]
    fn test_build_config_items_plugin_reads_existing_values() {
        use std::collections::HashMap;
        let mut config = DaemonConfig::default();
        let mut ws_cfg = HashMap::new();
        ws_cfg.insert("enabled".to_string(), serde_json::Value::Bool(false));
        ws_cfg.insert("api_key".to_string(), serde_json::Value::String("sk-test".to_string()));
        config.plugins.insert("web_search".to_string(), ws_cfg.into());

        let metas = vec![omnish_daemon::plugin::PluginConfigMeta {
            name: "web_search".to_string(),
            config_params: vec![omnish_daemon::plugin::ConfigParam {
                name: "api_key".to_string(),
                label: "API key".to_string(),
                kind: "text".to_string(),
            }],
        }];
        let (items, _handlers) = build_config_items(&config, &metas, &[]);

        let toggle = items.iter().find(|i| i.path == "plugins.web_search.enabled").unwrap();
        match &toggle.kind {
            ConfigItemKind::Toggle { value } => assert!(!value, "should be disabled"),
            _ => panic!("expected Toggle"),
        }

        let api_key = items.iter().find(|i| i.path == "plugins.web_search.api_key").unwrap();
        match &api_key.kind {
            ConfigItemKind::TextInput { value } => assert_eq!(value, "sk-test"),
            _ => panic!("expected TextInput"),
        }
    }

    #[test]
    fn test_plugin_provider_switch_resets_key_and_base_url() {
        let cfg = tmp_cfg(
            "[plugins.web_search]\nenabled = true\nprovider = \"brave\"\napi_key = \"brave-key\"\nbase_url = \"https://brave.example\"\n",
        );
        apply_config_changes(&cfg, &[
            ConfigChange { path: "plugins.web_search.provider".into(), value: " DeepSeek ".into() },
        ]).unwrap();
        let out = std::fs::read_to_string(&cfg).unwrap();
        let parsed: DaemonConfig = toml::from_str(&out).unwrap();
        let plugin = &parsed.plugins["web_search"];
        assert_eq!(plugin.get_string("provider", ""), "deepseek");
        assert_eq!(plugin.get_opt_string("api_key"), None, "got:\n{out}");
        assert_eq!(plugin.get_opt_string("base_url"), None, "got:\n{out}");
        assert!(plugin.get_bool("enabled", false));

        // Supplying a new key and endpoint in the same batch is honored.
        let cfg = tmp_cfg(
            "[plugins.web_fetch]\nprovider = \"jina\"\napi_key = \"old\"\nbase_url = \"https://old\"\n",
        );
        apply_config_changes(&cfg, &[
            ConfigChange { path: "plugins.web_fetch.provider".into(), value: "deepseek".into() },
            ConfigChange { path: "plugins.web_fetch.api_key".into(), value: "new-key".into() },
            ConfigChange { path: "plugins.web_fetch.base_url".into(), value: "https://new".into() },
        ]).unwrap();
        let parsed: DaemonConfig = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        let plugin = &parsed.plugins["web_fetch"];
        assert_eq!(plugin.get_string("api_key", ""), "new-key");
        assert_eq!(plugin.get_string("base_url", ""), "https://new");
    }

    #[test]
    fn test_plugin_legacy_provider_explicit_preserves_config() {
        for (plugin, legacy) in [("web_search", "brave"), ("web_fetch", "jina")] {
            let cfg = tmp_cfg(&format!(
                "[plugins.{plugin}]\napi_key = \"old-key\"\nbase_url = \"https://old.example\"\n"
            ));
            apply_config_changes(&cfg, &[
                ConfigChange { path: format!("plugins.{plugin}.provider"), value: legacy.into() },
            ]).unwrap();
            let parsed: DaemonConfig = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
            let plugin_cfg = &parsed.plugins[plugin];
            assert_eq!(plugin_cfg.get_string("provider", ""), legacy);
            assert_eq!(plugin_cfg.get_string("api_key", ""), "old-key");
            assert_eq!(plugin_cfg.get_string("base_url", ""), "https://old.example");

            let cfg = tmp_cfg(&format!(
                "[plugins.{plugin}]\napi_key = \"old-key\"\nbase_url = \"https://old.example\"\n"
            ));
            apply_config_changes(&cfg, &[
                ConfigChange { path: format!("plugins.{plugin}.provider"), value: "deepseek".into() },
            ]).unwrap();
            let parsed: DaemonConfig = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
            let plugin_cfg = &parsed.plugins[plugin];
            assert_eq!(plugin_cfg.get_opt_string("api_key"), None, "{plugin}");
            assert_eq!(plugin_cfg.get_opt_string("base_url"), None, "{plugin}");
        }
    }

    #[test]
    fn test_plugin_provider_validation_rejects_bad_values() {
        let cfg = tmp_cfg("[plugins.web_fetch]\nprovider = \"jina\"\napi_key = \"old\"\n");
        let before = std::fs::read_to_string(&cfg).unwrap();
        for bad in ["DeepSeeek", "", "jina deepseek"] {
            let err = match apply_config_changes(&cfg, &[
                ConfigChange { path: "plugins.web_fetch.provider".into(), value: bad.into() },
            ]) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{bad}: expected unsupported provider error"),
            };
            assert!(err.contains("unsupported provider"), "{bad}: {err}");
        }
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
        // Case and whitespace normalize to the supported value.
        apply_config_changes(&cfg, &[
            ConfigChange { path: "plugins.web_fetch.provider".into(), value: " JINA ".into() },
        ]).unwrap();
        let parsed: DaemonConfig =
            toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed.plugins["web_fetch"].get_string("provider", ""), "jina");
        assert_eq!(parsed.plugins["web_fetch"].get_string("api_key", ""), "old");
    }

    /// Guard test: every config schema path must map to a ConfigSection that
    /// has diff + notify implemented in ConfigWatcher::reload().
    ///
    /// When you add a new section to config_schema.toml, this test will fail
    /// until the corresponding ConfigSection is added to WATCHED_SECTIONS
    /// and its diff logic is implemented in config_watcher.rs.
    ///
    /// Run with: cargo test -p omnish-daemon -- --ignored test_all_schema_paths
    #[test]
    #[ignore]
    fn test_all_schema_paths_covered_by_config_watcher() {
        use crate::config_watcher::{ConfigSection, ConfigWatcher};
        use std::collections::HashSet;

        let watched: HashSet<ConfigSection> = ConfigWatcher::WATCHED_SECTIONS.iter().copied().collect();
        let schema = parse_schema();

        let mut missing: Vec<(String, ConfigSection)> = Vec::new();

        for item in &schema {
            // Use toml_key if present, otherwise derive from path
            let toml_root = item.toml_key.as_deref()
                .unwrap_or(&item.path)
                .split('.')
                .next()
                .unwrap_or("");

            if let Some(section) = ConfigSection::from_toml_key(toml_root) {
                if !watched.contains(&section) {
                    missing.push((item.path.clone(), section));
                }
            }
            // Items with no ConfigSection mapping (e.g. listen_addr) are
            // intentionally excluded - they require a daemon restart.
        }

        // Deduplicate by section for a cleaner error message
        let mut missing_sections: Vec<ConfigSection> = missing.iter()
            .map(|(_, s)| *s)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        missing_sections.sort_by_key(|s| format!("{:?}", s));

        assert!(
            missing_sections.is_empty(),
            "Config schema has items in sections not covered by ConfigWatcher::WATCHED_SECTIONS.\n\
             Missing sections: {:?}\n\
             Example paths: {:?}\n\
             Add these sections to WATCHED_SECTIONS and implement their diff in reload().",
            missing_sections,
            missing.iter().take(5).map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        );
    }
}
