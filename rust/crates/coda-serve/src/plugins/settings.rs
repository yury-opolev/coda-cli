//! The `plugins` settings key and the legacy shapes it replaced.
//!
//! Only the **user** settings file is read: a project settings file must not
//! be able to point Coda at arbitrary directories on the machine.
//!
//! ```json
//! "plugins": {
//!   "enabled": { "deep-review": true },
//!   "paths": [ "D:/src/my-marketplace/plugins/owasp-pr-review" ],
//!   "marketplaces": {
//!     "local-dev": { "source": "directory", "path": "D:/src/my-marketplace" },
//!     "team": { "source": "git", "url": "https://github.com/org/plugins.git", "ref": "v2" }
//!   },
//!   "management": "enabled"
//! }
//! ```
//!
//! `management` is `"enabled"` (the default when absent); any other value —
//! `"disabled"`, `false`, a typo — disables it (fail closed), and so does a
//! settings file that cannot be read. When disabled the plugin service
//! refuses every change (discovery is unaffected).
//!
//! Legacy shapes are still read so nothing a user configured disappears:
//! top-level `marketplaces.<id> = "<source>"` (a directory, a git URL with an
//! optional `#ref`, or a GitHub `owner/repo`) and the `disabledPlugins` /
//! `explicitlyEnabled` lists of `plugin-state.json`. The plugin service
//! migrates both into the shape above before its first write
//! (see [`super::migrate`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::install;
use super::PluginSource;

/// How a marketplace is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketplaceKind {
    /// A local folder, read in place.
    Directory,
    /// A git repository cloned under `~/.coda/marketplaces/<id>`.
    Git { url: String },
}

/// One `plugins.marketplaces` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceRef {
    pub id: String,
    pub kind: MarketplaceKind,
    /// The directory scanned for plugins.
    pub path: PathBuf,
    /// Git ref to track (settings key `ref`).
    pub git_ref: Option<String>,
    /// Read from the legacy top-level `marketplaces` key.
    pub legacy: bool,
}

impl MarketplaceRef {
    /// What this marketplace's catalog may point at: a directory, or a
    /// clone of a local repository, is local; anything cloned from a
    /// remote is not.
    pub fn locality(&self) -> super::catalog::Locality {
        match &self.kind {
            MarketplaceKind::Directory => super::catalog::Locality::Local,
            MarketplaceKind::Git { url } => super::catalog::Locality::of_git_url(url),
        }
    }
}

/// What a legacy top-level `marketplaces.<id>` string names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacySource {
    /// An existing local directory (the string as written).
    Directory(String),
    Git {
        url: String,
        git_ref: Option<String>,
    },
}

/// Classifies a legacy marketplace source string; `None` when Coda cannot
/// use it (e.g. an HTTP URL to a catalog JSON file).
pub fn classify_legacy_source(source: &str) -> Option<LegacySource> {
    let s = source.trim();
    if s.is_empty() {
        return None;
    }
    if expand_home(s).is_dir() {
        return Some(LegacySource::Directory(s.to_owned()));
    }
    let (base, git_ref) = install::split_ref(s);
    if install::is_github_shorthand(&base) {
        return Some(LegacySource::Git {
            url: install::github_url(&base),
            git_ref,
        });
    }
    if install::looks_like_git_url(&base) && !base.to_ascii_lowercase().ends_with(".json") {
        return Some(LegacySource::Git { url: base, git_ref });
    }
    None
}

/// The parsed `plugins` settings.
#[derive(Debug, Clone, Default)]
pub struct PluginSettings {
    pub enabled: BTreeMap<String, bool>,
    pub paths: Vec<PathBuf>,
    pub marketplaces: Vec<MarketplaceRef>,
    /// `disabledPlugins` from `~/.coda/plugin-state.json` (written by the TUI).
    pub legacy_disabled: BTreeSet<String>,
    /// `explicitlyEnabled` from the same file.
    pub legacy_enabled: BTreeSet<String>,
}

impl PluginSettings {
    /// Reads `settings["plugins"]`. Shape problems are returned as messages
    /// rather than failing: one bad entry must not hide every plugin.
    pub fn from_settings(settings: &Value, coda_dir: &Path) -> (Self, Vec<String>) {
        let mut out = Self::default();
        let mut errors = Vec::new();
        out.read_plugins_key(settings, coda_dir, &mut errors);
        out.read_legacy_marketplaces(settings, coda_dir, &mut errors);
        (out, errors)
    }

    /// Top-level `marketplaces.<id> = "<source>"`, written by older TUIs.
    fn read_legacy_marketplaces(
        &mut self,
        settings: &Value,
        coda_dir: &Path,
        errors: &mut Vec<String>,
    ) {
        let Some(map) = settings.get("marketplaces").and_then(Value::as_object) else {
            return;
        };
        for (id, value) in map {
            let Some(src) = value.as_str() else {
                continue;
            };
            if self.marketplaces.iter().any(|m| m.id == *id) {
                continue;
            }
            if !super::manifest::is_valid_name(id) {
                errors.push(format!("legacy marketplace id '{id}' is not valid"));
                continue;
            }
            match classify_legacy_source(src) {
                Some(LegacySource::Git { .. }) if !super::manifest::is_safe_dir_name(id) => {
                    errors.push(unsafe_git_id(id))
                }
                Some(LegacySource::Directory(path)) => self.marketplaces.push(MarketplaceRef {
                    id: id.clone(),
                    kind: MarketplaceKind::Directory,
                    path: expand_home(&path),
                    git_ref: None,
                    legacy: true,
                }),
                Some(LegacySource::Git { url, git_ref }) => {
                    self.marketplaces.push(MarketplaceRef {
                        id: id.clone(),
                        kind: MarketplaceKind::Git { url },
                        path: git_marketplace_dir(coda_dir, id),
                        git_ref,
                        legacy: true,
                    })
                }
                None => errors.push(format!(
                    "legacy marketplace '{id}' ({src}) uses an unsupported source; \
                     register a directory, a git URL or a GitHub owner/repo with \
                     `coda plugin marketplace add`"
                )),
            }
        }
    }

    fn read_plugins_key(&mut self, settings: &Value, coda_dir: &Path, errors: &mut Vec<String>) {
        let out = self;
        let Some(plugins) = settings.get("plugins") else {
            return;
        };
        let Some(plugins) = plugins.as_object() else {
            errors.push("settings `plugins` must be an object".to_owned());
            return;
        };

        match plugins.get("enabled") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (name, value) in map {
                    match value.as_bool() {
                        Some(b) => {
                            out.enabled.insert(name.clone(), b);
                        }
                        None => errors.push(format!(
                            "settings `plugins.enabled.{name}` must be true or false"
                        )),
                    }
                }
            }
            Some(_) => errors.push("settings `plugins.enabled` must be an object".to_owned()),
        }

        match plugins.get("paths") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    match item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(p) => out.paths.push(expand_home(p)),
                        None => errors
                            .push("settings `plugins.paths` entries must be strings".to_owned()),
                    }
                }
            }
            Some(_) => errors.push("settings `plugins.paths` must be an array".to_owned()),
        }

        match plugins.get("marketplaces") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (id, def) in map {
                    match parse_marketplace(id, def, coda_dir) {
                        Ok(m) => out.marketplaces.push(m),
                        Err(e) => errors.push(e),
                    }
                }
            }
            Some(_) => errors.push("settings `plugins.marketplaces` must be an object".to_owned()),
        }
    }

    /// Reads the legacy disable list. Missing or malformed files are ignored.
    pub fn with_legacy_state(mut self, coda_dir: &Path) -> Self {
        let path = coda_dir.join("plugin-state.json");
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(doc) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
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
                self.legacy_disabled.extend(names("disabledPlugins"));
                self.legacy_enabled.extend(names("explicitlyEnabled"));
            }
        }
        self
    }

    /// Whether a plugin from `source` is enabled.
    ///
    /// An explicit `plugins.enabled` entry always wins. Otherwise a plugin
    /// offered by a marketplace stays off until enabled (a marketplace is a
    /// catalogue, not an install), and every other source is on unless the
    /// legacy state disabled it.
    pub fn is_enabled(&self, name: &str, source: &PluginSource) -> bool {
        if let Some(explicit) = self.enabled.get(name) {
            return *explicit;
        }
        if self.legacy_disabled.contains(name) {
            return false;
        }
        if self.legacy_enabled.contains(name) {
            return true;
        }
        !matches!(source, PluginSource::Marketplace(_))
    }
}

fn parse_marketplace(id: &str, def: &Value, coda_dir: &Path) -> Result<MarketplaceRef, String> {
    if !super::manifest::is_valid_name(id) {
        return Err(format!("marketplace id '{id}' is not valid"));
    }
    let obj = def
        .as_object()
        .ok_or_else(|| format!("settings `plugins.marketplaces.{id}` must be an object"))?;
    let source = obj
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("directory");
    let path = obj.get("path").and_then(Value::as_str).map(expand_home);
    let git_ref = obj
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned);
    match source {
        "directory" => {
            let path = path.ok_or_else(|| format!("marketplace '{id}' needs a `path`"))?;
            Ok(MarketplaceRef {
                id: id.to_owned(),
                kind: MarketplaceKind::Directory,
                path,
                git_ref: None,
                legacy: false,
            })
        }
        "git" => {
            if !super::manifest::is_safe_dir_name(id) {
                return Err(unsafe_git_id(id));
            }
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())
                .ok_or_else(|| format!("marketplace '{id}' needs a `url`"))?;
            Ok(MarketplaceRef {
                id: id.to_owned(),
                kind: MarketplaceKind::Git {
                    url: url.to_owned(),
                },
                path: path.unwrap_or_else(|| git_marketplace_dir(coda_dir, id)),
                git_ref,
                legacy: false,
            })
        }
        other => Err(format!(
            "marketplace '{id}' has an unsupported source '{other}'"
        )),
    }
}

/// A git marketplace id is also its clone directory, so it must not be one
/// Windows would alias (`team.` is `team`, `...` is the parent).
fn unsafe_git_id(id: &str) -> String {
    format!(
        "git marketplace id '{id}' cannot be used as a directory name; \
         remove it and add the marketplace again under another id"
    )
}

/// Where a git marketplace is cloned.
pub fn git_marketplace_dir(coda_dir: &Path, id: &str) -> PathBuf {
    coda_dir.join("marketplaces").join(id)
}

/// Expands a leading `~` to the profile root.
pub(crate) fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return coda_auth::coda_home().join(rest);
    }
    PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_documented_shape_is_parsed() {
        let coda = Path::new("C:/home/.coda");
        let (s, errors) = PluginSettings::from_settings(
            &json!({"plugins": {
                "enabled": {"a": true, "b": false},
                "paths": ["D:/src/p"],
                "marketplaces": {
                    "local": {"source": "directory", "path": "D:/m"},
                    "team": {"source": "git", "url": "https://x/y.git"}
                }
            }}),
            coda,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(s.enabled.get("a"), Some(&true));
        assert_eq!(s.paths, vec![PathBuf::from("D:/src/p")]);
        assert_eq!(s.marketplaces.len(), 2);
        let team = s.marketplaces.iter().find(|m| m.id == "team").unwrap();
        assert_eq!(team.path, coda.join("marketplaces").join("team"));
    }

    #[test]
    fn a_structured_entry_may_pin_a_ref() {
        let (s, errors) = PluginSettings::from_settings(
            &json!({"plugins": {"marketplaces": {
                "team": {"source": "git", "url": "https://x/y.git", "ref": "v2"}
            }}}),
            Path::new("."),
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(s.marketplaces[0].git_ref.as_deref(), Some("v2"));
        assert!(!s.marketplaces[0].legacy);
    }

    #[test]
    fn legacy_top_level_marketplaces_are_read() {
        let coda = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let (s, errors) = PluginSettings::from_settings(
            &json!({
                "marketplaces": {
                    "local": local.path().to_string_lossy(),
                    "pinned": "https://example.com/o/r.git#v1",
                    "short": "anthropics/claude-code",
                    "catalog": "https://example.com/marketplace.json",
                    "taken": "https://example.com/other.git",
                    "odd": 3
                },
                "plugins": {"marketplaces": {
                    "taken": {"source": "directory", "path": "D:/m"}
                }}
            }),
            coda.path(),
        );
        let find = |id: &str| s.marketplaces.iter().find(|m| m.id == id).unwrap();
        assert_eq!(find("local").kind, MarketplaceKind::Directory);
        assert_eq!(find("local").path, local.path());
        assert!(find("local").legacy);
        let pinned = find("pinned");
        assert_eq!(
            pinned.kind,
            MarketplaceKind::Git {
                url: "https://example.com/o/r.git".into()
            }
        );
        assert_eq!(pinned.git_ref.as_deref(), Some("v1"));
        assert_eq!(pinned.path, git_marketplace_dir(coda.path(), "pinned"));
        assert_eq!(
            find("short").kind,
            MarketplaceKind::Git {
                url: "https://github.com/anthropics/claude-code.git".into()
            }
        );
        let taken = find("taken");
        assert!(!taken.legacy, "the structured entry wins");
        assert_eq!(s.marketplaces.len(), 4);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("legacy marketplace 'catalog'"),
            "{errors:?}"
        );
        assert!(errors[0].contains("unsupported source"), "{errors:?}");
    }

    /// `...` and `team.` are valid names, but as clone directories Windows
    /// would alias them (trailing dots are stripped), so git entries with
    /// such ids are reported, never registered.
    #[test]
    fn git_marketplace_ids_must_be_safe_directory_names() {
        let (s, errors) = PluginSettings::from_settings(
            &json!({
                "marketplaces": {"...": "https://x/a.git", "nul": "o/r"},
                "plugins": {"marketplaces": {
                    "team.": {"source": "git", "url": "https://x/y.git"},
                    "dir.": {"source": "directory", "path": "D:/m"}
                }}
            }),
            Path::new("."),
        );
        let ids: Vec<&str> = s.marketplaces.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["dir."], "{errors:?}");
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("'...'")), "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("'team.'")), "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("'nul'")), "{errors:?}");
    }

    #[test]
    fn wrong_shapes_are_reported_not_fatal() {
        let (s, errors) = PluginSettings::from_settings(
            &json!({"plugins": {
                "enabled": {"a": "yes"},
                "paths": [3, "D:/ok"],
                "marketplaces": {"m": {"source": "ftp"}, "n": {"source": "directory"}}
            }}),
            Path::new("."),
        );
        assert_eq!(s.paths, vec![PathBuf::from("D:/ok")]);
        assert_eq!(errors.len(), 4, "{errors:?}");
        let (_, errors) = PluginSettings::from_settings(&json!({"plugins": []}), Path::new("."));
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn enablement_rules() {
        let mut s = PluginSettings::default();
        let market = PluginSource::Marketplace("m".into());
        assert!(s.is_enabled("p", &PluginSource::User));
        assert!(s.is_enabled("p", &PluginSource::Path));
        assert!(s.is_enabled("p", &PluginSource::Project));
        assert!(
            !s.is_enabled("p", &market),
            "marketplace plugins are opt-in"
        );

        s.legacy_disabled.insert("p".into());
        assert!(!s.is_enabled("p", &PluginSource::User));

        s.enabled.insert("p".into(), true);
        assert!(
            s.is_enabled("p", &PluginSource::User),
            "explicit settings win"
        );
        assert!(s.is_enabled("p", &market));
        s.enabled.insert("p".into(), false);
        assert!(!s.is_enabled("p", &PluginSource::Path));
    }

    #[test]
    fn the_legacy_disable_list_is_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plugin-state.json"),
            r#"{"disabledPlugins":["old"],"explicitlyEnabled":["m"]}"#,
        )
        .unwrap();
        let s = PluginSettings::default().with_legacy_state(dir.path());
        assert!(!s.is_enabled("old", &PluginSource::User));
        assert!(
            s.is_enabled("m", &PluginSource::Marketplace("x".into())),
            "the TUI's /plugin enable counts"
        );
    }
}
