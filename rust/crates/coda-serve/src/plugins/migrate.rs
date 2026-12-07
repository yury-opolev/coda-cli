//! Explicit migration of legacy plugin settings into the unified schema.
//!
//! Older TUIs wrote two shapes the engine never read:
//!
//! * top-level `marketplaces.<id> = "<source>"` in `settings.json`, and
//! * `disabledPlugins` / `explicitlyEnabled` lists in `plugin-state.json`.
//!
//! [`migrate`] rewrites them into `plugins.marketplaces` and
//! `plugins.enabled`. It is pure (apart from checking whether a legacy source
//! names an existing directory) and idempotent; the plugin service persists
//! its output before any write of its own.

use serde_json::{json, Map, Value};

use super::settings::{classify_legacy_source, LegacySource};

/// The result of [`migrate`].
#[derive(Debug, Clone, PartialEq)]
pub struct Migration {
    /// The settings document after migration (unchanged when nothing applied).
    pub settings: Value,
    /// The new `plugin-state.json` document, or `None` when it is unchanged.
    pub plugin_state: Option<Value>,
    /// One human-readable line per change.
    pub notes: Vec<String>,
    /// Legacy entries left in place because Coda cannot use them.
    pub unmigrated: Vec<String>,
}

impl Migration {
    /// `true` when applying this migration would change a file.
    pub fn changed(&self) -> bool {
        !self.notes.is_empty()
    }
}

/// Migrates the legacy shapes in `settings` and `plugin_state`.
pub fn migrate(settings: &Value, plugin_state: Option<&Value>) -> Migration {
    let mut out = Migration {
        settings: settings.clone(),
        plugin_state: None,
        notes: Vec::new(),
        unmigrated: Vec::new(),
    };
    let Some(root) = out.settings.as_object_mut() else {
        return out;
    };
    if root.get("plugins").is_some_and(|p| !p.is_object()) {
        out.unmigrated.push(
            "settings `plugins` is not an object; legacy plugin settings were left in place".into(),
        );
        return out;
    }
    migrate_marketplaces(root, &mut out.notes, &mut out.unmigrated);
    if let Some(state) = plugin_state {
        out.plugin_state = migrate_plugin_state(root, state, &mut out.notes);
    }
    out
}

fn sub_object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let v = map.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    v.as_object_mut().expect("object")
}

fn migrate_marketplaces(
    root: &mut Map<String, Value>,
    notes: &mut Vec<String>,
    unmigrated: &mut Vec<String>,
) {
    let Some(legacy) = root.get("marketplaces").and_then(Value::as_object).cloned() else {
        return;
    };
    let mut remaining = legacy.clone();
    for (id, value) in &legacy {
        let Some(src) = value.as_str() else {
            unmigrated.push(format!(
                "legacy marketplace '{id}' has an unrecognised shape; left in place"
            ));
            continue;
        };
        let registered = root
            .get("plugins")
            .and_then(|p| p.get("marketplaces"))
            .and_then(|m| m.get(id))
            .is_some();
        if registered {
            remaining.remove(id);
            notes.push(format!(
                "legacy marketplace '{id}' ({src}) is already registered under plugins.marketplaces; dropped the legacy entry"
            ));
            continue;
        }
        let entry = if !super::manifest::is_valid_name(id) {
            None
        } else {
            match classify_legacy_source(src) {
                Some(LegacySource::Directory(path)) => {
                    Some(json!({"source": "directory", "path": path}))
                }
                Some(LegacySource::Git { url, git_ref }) => {
                    let mut e = json!({"source": "git", "url": url});
                    if let Some(r) = git_ref {
                        e["ref"] = Value::String(r);
                    }
                    Some(e)
                }
                None => None,
            }
        };
        match entry {
            Some(entry) => {
                sub_object(sub_object(root, "plugins"), "marketplaces").insert(id.clone(), entry);
                remaining.remove(id);
                notes.push(format!(
                    "migrated legacy marketplace '{id}' ({src}) to plugins.marketplaces.{id}"
                ));
            }
            None => unmigrated.push(format!(
                "legacy marketplace '{id}' ({src}) uses an unsupported source; left in place"
            )),
        }
    }
    if remaining.is_empty() {
        root.remove("marketplaces");
    } else if remaining.len() != legacy.len() {
        root.insert("marketplaces".into(), Value::Object(remaining));
    }
}

fn migrate_plugin_state(
    root: &mut Map<String, Value>,
    state: &Value,
    notes: &mut Vec<String>,
) -> Option<Value> {
    let doc = state.as_object()?;
    if !doc.contains_key("disabledPlugins") && !doc.contains_key("explicitlyEnabled") {
        return None;
    }
    let names = |key: &str| -> Vec<String> {
        doc.get(key)
            .and_then(Value::as_array)
            .map(|l| {
                l.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    for (key, value) in [("disabledPlugins", false), ("explicitlyEnabled", true)] {
        for name in names(key) {
            let explicit = root
                .get("plugins")
                .and_then(|p| p.get("enabled"))
                .and_then(|e| e.get(&name))
                .is_some();
            if explicit {
                continue;
            }
            sub_object(sub_object(root, "plugins"), "enabled")
                .insert(name.clone(), Value::Bool(value));
            notes.push(format!(
                "plugin '{name}' {} (moved from plugin-state.json {key} to plugins.enabled)",
                if value { "enabled" } else { "disabled" }
            ));
        }
    }
    let mut rest = doc.clone();
    rest.remove("disabledPlugins");
    rest.remove("explicitlyEnabled");
    notes.push("removed the disabledPlugins/explicitlyEnabled lists from plugin-state.json".into());
    Some(Value::Object(rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_marketplaces_move_under_plugins() {
        let local = tempfile::tempdir().unwrap();
        let local_s = local.path().to_string_lossy().into_owned();
        let m = migrate(
            &json!({
                "theme": "dark",
                "marketplaces": {
                    "local": local_s,
                    "team": "https://example.com/t.git#v2",
                    "short": "o/r"
                }
            }),
            None,
        );
        assert_eq!(m.settings["theme"], "dark");
        assert!(m.settings.get("marketplaces").is_none(), "{}", m.settings);
        let markets = &m.settings["plugins"]["marketplaces"];
        assert_eq!(
            markets["local"],
            json!({"source": "directory", "path": local_s})
        );
        assert_eq!(
            markets["team"],
            json!({"source": "git", "url": "https://example.com/t.git", "ref": "v2"})
        );
        assert_eq!(
            markets["short"],
            json!({"source": "git", "url": "https://github.com/o/r.git"})
        );
        assert_eq!(m.notes.len(), 3, "{:?}", m.notes);
        assert!(m.unmigrated.is_empty());
        assert!(m.plugin_state.is_none());
    }

    #[test]
    fn a_structured_entry_is_never_overwritten() {
        let m = migrate(
            &json!({
                "marketplaces": {"team": "https://example.com/new.git"},
                "plugins": {"marketplaces": {"team": {"source": "directory", "path": "D:/m"}}}
            }),
            None,
        );
        assert_eq!(
            m.settings["plugins"]["marketplaces"]["team"],
            json!({"source": "directory", "path": "D:/m"})
        );
        assert!(m.settings.get("marketplaces").is_none());
        assert!(m.notes[0].contains("already registered"), "{:?}", m.notes);
    }

    #[test]
    fn unmigratable_entries_stay_and_are_reported() {
        let m = migrate(
            &json!({"marketplaces": {
                "catalog": "https://example.com/marketplace.json",
                "team": "https://example.com/t.git"
            }}),
            None,
        );
        assert_eq!(
            m.settings["marketplaces"],
            json!({"catalog": "https://example.com/marketplace.json"})
        );
        assert!(m.settings["plugins"]["marketplaces"]["team"].is_object());
        assert_eq!(m.unmigrated.len(), 1);
        assert!(m.unmigrated[0].contains("catalog"));
    }

    #[test]
    fn plugin_state_lists_become_explicit_enablement() {
        let m = migrate(
            &json!({"plugins": {"enabled": {"kept": true}}}),
            Some(&json!({
                "disabledPlugins": ["off", "kept"],
                "explicitlyEnabled": ["on"],
                "other": 1
            })),
        );
        let enabled = &m.settings["plugins"]["enabled"];
        assert_eq!(enabled["off"], false);
        assert_eq!(enabled["on"], true);
        assert_eq!(enabled["kept"], true, "an explicit setting wins");
        assert_eq!(m.plugin_state, Some(json!({"other": 1})));
        assert_eq!(m.notes.len(), 3, "{:?}", m.notes);
    }

    #[test]
    fn migration_is_idempotent_and_reports_nothing_when_clean() {
        let first = migrate(
            &json!({"theme": "x", "marketplaces": {"team": "https://e/t.git"}}),
            Some(&json!({"disabledPlugins": ["a"]})),
        );
        let second = migrate(&first.settings, first.plugin_state.as_ref());
        assert_eq!(second.settings, first.settings);
        assert!(second.notes.is_empty(), "{:?}", second.notes);
        assert!(second.plugin_state.is_none());

        let clean = migrate(&json!({"theme": "x"}), Some(&json!({"other": 1})));
        assert_eq!(clean.settings, json!({"theme": "x"}));
        assert!(clean.notes.is_empty() && clean.plugin_state.is_none());
    }
}
