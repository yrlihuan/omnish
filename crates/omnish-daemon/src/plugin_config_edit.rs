//! CLI helpers used by install.sh to read and update a plugin section with
//! TOML semantics instead of rewriting the whole section by hand.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use toml_edit::{DocumentMut, Item, Value as TomlValue};

#[derive(Debug, Default, Deserialize)]
struct PluginEditInput {
    #[serde(default)]
    set: BTreeMap<String, String>,
    #[serde(default)]
    remove: Vec<String>,
    #[serde(default)]
    version: Option<String>,
}

fn bytes_version(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn config_version(path: &Path) -> Result<String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes_version(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("missing".to_string()),
        Err(e) => Err(e.into()),
    }
}

fn scalar_json(item: &Item) -> Option<serde_json::Value> {
    match item {
        Item::Value(value) => match value {
            TomlValue::String(s) => Some(serde_json::Value::String(s.value().clone())),
            TomlValue::Boolean(b) => Some(serde_json::Value::Bool(*b.value())),
            TomlValue::Integer(i) => Some(serde_json::Value::Number((*i.value()).into())),
            TomlValue::Float(f) => serde_json::Number::from_f64(*f.value())
                .map(serde_json::Value::Number),
            _ => None,
        },
        _ => None,
    }
}

pub fn read_plugin_section(path: &Path, plugin: &str) -> Result<serde_json::Value> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({
                "exists": false,
                "version": "missing",
                "values": {}
            }));
        }
        Err(e) => return Err(e.into()),
    };
    let version = bytes_version(&bytes);
    let content = String::from_utf8(bytes)
        .with_context(|| format!("invalid UTF-8 in {}", path.display()))?;
    let doc = content
        .parse::<DocumentMut>()
        .with_context(|| format!("invalid TOML in {}", path.display()))?;

    let mut exists = false;
    let mut values = serde_json::Map::new();
    if let Some(section) = doc
        .get("plugins")
        .and_then(|item| item.as_table_like())
        .and_then(|plugins| plugins.get(plugin))
        .and_then(|item| item.as_table_like())
    {
        exists = true;
        for (key, item) in section.iter() {
            if let Some(value) = scalar_json(item) {
                values.insert(key.to_string(), value);
            }
        }
    }
    Ok(serde_json::json!({ "exists": exists, "version": version, "values": values }))
}

pub fn write_plugin_section(path: &Path, plugin: &str, input: &str) -> Result<()> {
    let edit: PluginEditInput = serde_json::from_str(input)?;
    let target = if path.try_exists()? {
        path.canonicalize()?
    } else {
        path.to_path_buf()
    };
    let _lock = omnish_common::config_edit::lock_config_file(&target)?;
    if let Some(expected) = &edit.version {
        let current = config_version(&target)?;
        if &current != expected {
            bail!(
                "{} changed while configuring plugin '{}'; refusing to overwrite (rerun setup)",
                target.display(),
                plugin
            );
        }
    }
    let staged = crate::task_store::StagedConfig::new(&target)?;
    let content = std::fs::read_to_string(staged.path())?;
    let mut doc = content
        .parse::<DocumentMut>()
        .with_context(|| format!("invalid TOML in {}", target.display()))?;

    for key in &edit.remove {
        let full_key = format!("plugins.{}.{}", plugin, key);
        omnish_common::config_edit::remove_toml_key_in_doc(&mut doc, &full_key)?;
    }
    for (key, value) in &edit.set {
        let full_key = format!("plugins.{}.{}", plugin, key);
        omnish_common::config_edit::set_toml_nested_in_doc(
            &mut doc,
            &full_key,
            toml_edit::value(value.clone()),
        )?;
    }

    let output = doc.to_string();
    let output = if output.ends_with('\n') {
        output
    } else {
        format!("{}\n", output)
    };
    toml::from_str::<toml::Value>(&output)
        .with_context(|| format!("invalid TOML after updating {}", target.display()))?;

    std::fs::write(staged.path(), output)?;
    staged
        .commit()
        .with_context(|| format!("failed to replace {}", target.display()))?;
    Ok(())
}

pub fn run_cli(args: &[String]) -> Result<()> {
    match args {
        [mode, path, plugin] if mode == "--plugin-config-read" => {
            let section = read_plugin_section(Path::new(path), plugin)?;
            println!("{}", serde_json::to_string(&section)?);
            Ok(())
        }
        [mode, path, plugin] if mode == "--plugin-config-write" => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            write_plugin_section(Path::new(path), plugin, &input)
        }
        _ => bail!("usage: omnish-daemon --plugin-config-read|write <config> <plugin>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_plugin_section_with_toml_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.toml");
        std::fs::write(
            &path,
            "[plugins.web_fetch] # configured\n\"api_key\" = \"old-key\"\nprovider = \"deepseek\"\nenabled = false\nbase_url = \"https://old.example/#frag\"\n",
        )
        .unwrap();

        let before = read_plugin_section(&path, "web_fetch").unwrap();
        assert_eq!(before["exists"], true);
        assert_eq!(before["values"]["api_key"], "old-key");
        assert_eq!(before["values"]["base_url"], "https://old.example/#frag");

        write_plugin_section(
            &path,
            "web_fetch",
            r#"{"set":{"provider":"jina"},"remove":["api_key","base_url"]}"#,
        )
        .unwrap();

        let after = read_plugin_section(&path, "web_fetch").unwrap();
        assert_eq!(after["values"]["provider"], "jina");
        assert!(after["values"].get("api_key").is_none());
        assert!(after["values"].get("base_url").is_none());
        assert_eq!(after["values"]["enabled"], false);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# configured"), "{text}");
        assert!(text.contains("enabled = false"), "{text}");

        // Same-provider updates preserve a custom URL containing '#'.
        write_plugin_section(
            &path,
            "web_fetch",
            r#"{"set":{"provider":"jina","base_url":"https://old.example/#frag"}}"#,
        )
        .unwrap();
        let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            parsed["plugins"]["web_fetch"]["base_url"].as_str(),
            Some("https://old.example/#frag")
        );
    }

    #[test]
    fn rejects_stale_version_and_keeps_current_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.toml");
        std::fs::write(&path, "[plugins.web_fetch]\nprovider = \"deepseek\"\napi_key = \"A\"\n").unwrap();
        let first = read_plugin_section(&path, "web_fetch").unwrap();
        let version = first["version"].as_str().unwrap().to_string();

        // Another writer changes the config after the wizard read it.
        let other = "[plugins.web_fetch]\nprovider = \"jina\"\napi_key = \"B\"\nbase_url = \"https://other.example\"\n";
        std::fs::write(&path, other).unwrap();
        let input = serde_json::json!({
            "version": version,
            "set": {"provider": "deepseek", "api_key": "A"},
            "remove": []
        })
        .to_string();
        let err = write_plugin_section(&path, "web_fetch", &input)
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed while configuring"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), other);

        // Retrying with the fresh version succeeds.
        let fresh = read_plugin_section(&path, "web_fetch").unwrap();
        let input = serde_json::json!({
            "version": fresh["version"],
            "set": {"provider": "deepseek", "api_key": "A"},
            "remove": ["base_url"]
        })
        .to_string();
        write_plugin_section(&path, "web_fetch", &input).unwrap();
        let after = read_plugin_section(&path, "web_fetch").unwrap();
        assert_eq!(after["values"]["provider"], "deepseek");
        assert_eq!(after["values"]["api_key"], "A");
        assert!(after["values"].get("base_url").is_none());
    }

    #[test]
    fn invalid_toml_leaves_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.toml");
        let original = "[plugins.web_fetch]\nprovider = \"jina\"\n";
        std::fs::write(&path, original).unwrap();
        assert!(write_plugin_section(&path, "web_fetch", "not json").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::write(&path, "invalid = [").unwrap();
        assert!(write_plugin_section(&path, "web_fetch", r#"{"set":{"provider":"jina"}}"#).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid = [");
    }
}
