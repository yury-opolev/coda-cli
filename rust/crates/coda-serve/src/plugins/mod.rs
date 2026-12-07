//! Claude-format plugin discovery.
//!
//! One step finds every installed plugin and resolves which component
//! directories it contributes; everything else (skills, agents, MCP, hooks,
//! LSP, `plugins/list`, the `coda plugin` CLI) consumes the resulting
//! [`PluginSet`].
//!
//! # Discovery order
//!
//! user root (`~/.coda/plugins/<dir>`) → settings `plugins.paths` →
//! settings `plugins.marketplaces` → project root
//! (`<workspace>/.coda/plugins/<dir>`). A later plugin with the same name
//! replaces an earlier one (matching skill precedence) and the replacement is
//! recorded on the winner, never silent.
//!
//! # Failure isolation
//!
//! Every plugin is parsed on its own. Any problem is recorded in that
//! plugin's `errors` and discovery carries on; a malformed plugin is still
//! listed, it just contributes nothing.

pub mod catalog;
pub mod cli;
pub mod components;
pub mod install;
pub mod manifest;
pub mod migrate;
pub mod rpc;
pub mod service;
pub mod settings;
pub mod tool;
pub mod trust;
pub mod wiring;

#[cfg(test)]
mod host_tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub use manifest::PluginManifest;
pub use settings::{MarketplaceKind, MarketplaceRef, PluginSettings};

/// Where a plugin was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    User,
    Project,
    Path,
    Marketplace(String),
}

impl PluginSource {
    /// Wire form: `user`, `project`, `path` or `marketplace:<id>`.
    pub fn label(&self) -> String {
        match self {
            PluginSource::User => "user".into(),
            PluginSource::Project => "project".into(),
            PluginSource::Path => "path".into(),
            PluginSource::Marketplace(id) => format!("marketplace:{id}"),
        }
    }

    /// Project plugins come from an attacker-controllable checkout.
    pub fn is_project(&self) -> bool {
        matches!(self, PluginSource::Project)
    }
}

/// One discovered plugin.
#[derive(Debug, Clone)]
pub struct PluginDescriptor {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// Canonical plugin directory.
    pub root: PathBuf,
    pub source: PluginSource,
    /// `None` when the manifest could not be parsed (see `errors`).
    pub manifest: Option<PluginManifest>,
    /// The manifest file's bytes; approvals are keyed by them.
    pub manifest_bytes: Vec<u8>,
    pub enabled: bool,
    pub errors: Vec<String>,
    /// Informational notes, e.g. that this plugin replaced another.
    pub notes: Vec<String>,
    /// Features found but not supported (beyond unknown manifest keys, which
    /// are derived from `manifest_bytes`), e.g. Copilot CLI hooks.
    pub unsupported: Vec<String>,
    /// Existing skill directories (each holds `<skill>/SKILL.md`).
    pub skill_dirs: Vec<PathBuf>,
    /// Existing command directories (each holds `*.md`).
    pub command_dirs: Vec<PathBuf>,
    /// Existing agent directories (each holds `*.md`).
    pub agent_dirs: Vec<PathBuf>,
    /// Components that execute or connect; each needs approval.
    pub exec: Vec<trust::ExecComponent>,
}

impl PluginDescriptor {
    /// Contributes components: enabled and with a usable manifest.
    pub fn is_active(&self) -> bool {
        self.enabled && self.manifest.is_some()
    }
}

/// Everything discovery found, plus settings-level problems.
#[derive(Debug, Clone, Default)]
pub struct PluginSet {
    /// Sorted by name.
    pub plugins: Vec<PluginDescriptor>,
    /// Problems not attributable to one plugin (settings shape, missing paths).
    pub errors: Vec<String>,
}

impl PluginSet {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Plugins that contribute components.
    pub fn active(&self) -> impl Iterator<Item = &PluginDescriptor> {
        self.plugins.iter().filter(|p| p.is_active())
    }

    pub fn find(&self, name: &str) -> Option<&PluginDescriptor> {
        self.plugins
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }
}

/// Discovers the plugins visible from `workspace` with the user's settings
/// (`<CODA_HOME>/.coda/settings.json`).
pub fn load_for_workspace(workspace: &Path) -> PluginSet {
    let coda_dir = coda_auth::coda_dir();
    let settings = crate::settings::load_settings_json(&coda_dir.join("settings.json"));
    discover_from_settings(workspace, &coda_dir, &settings)
}

/// Discovers plugins using the user settings file and legacy state under
/// `coda_dir`.
pub fn discover_from_settings(workspace: &Path, coda_dir: &Path, settings: &Value) -> PluginSet {
    let (plugin_settings, errors) = PluginSettings::from_settings(settings, coda_dir);
    let plugin_settings = plugin_settings.with_legacy_state(coda_dir);
    let mut set = discover_plugins(workspace, coda_dir, &plugin_settings);
    set.errors.splice(0..0, errors);
    set
}

/// The discovery step. See the module documentation for the order.
pub fn discover_plugins(workspace: &Path, coda_dir: &Path, settings: &PluginSettings) -> PluginSet {
    let mut errors = Vec::new();
    let mut candidates: Vec<(PathBuf, PluginSource, Option<ManifestFallback>)> = Vec::new();

    for (root, fallback) in user_plugin_dirs(&coda_dir.join("plugins")) {
        candidates.push((root, PluginSource::User, fallback));
    }

    for path in &settings.paths {
        if !path.is_dir() {
            errors.push(format!("plugin path not found: {}", path.display()));
            continue;
        }
        if manifest::manifest_path(path).is_some() {
            candidates.push((path.clone(), PluginSource::Path, None));
            continue;
        }
        let children = plugin_children(path);
        if children.is_empty() {
            errors.push(format!("no plugin found at {}", path.display()));
        }
        candidates.extend(children.into_iter().map(|c| (c, PluginSource::Path, None)));
    }

    for market in &settings.marketplaces {
        let source = PluginSource::Marketplace(market.id.clone());
        match marketplace_plugins(market) {
            Ok((roots, problems)) => {
                errors.extend(problems);
                candidates.extend(
                    roots
                        .into_iter()
                        .map(|(r, fallback)| (r, source.clone(), fallback)),
                );
            }
            Err(e) => errors.push(e),
        }
    }

    for root in plugin_children(&workspace.join(".coda").join("plugins")) {
        candidates.push((root, PluginSource::Project, None));
    }

    let mut by_name: BTreeMap<String, PluginDescriptor> = BTreeMap::new();
    for (root, source, fallback) in candidates {
        let mut descriptor = load_descriptor(&root, source, settings, fallback.as_ref());
        let key = descriptor.name.to_ascii_lowercase();
        if let Some(previous) = by_name.remove(&key) {
            if previous.root == descriptor.root {
                // Listed twice (e.g. a path inside a marketplace): keep the
                // first, more specific, source.
                by_name.insert(key, previous);
                continue;
            }
            descriptor.notes.push(format!(
                "overrides the {} plugin at {}",
                previous.source.label(),
                previous.root.display()
            ));
        }
        by_name.insert(key, descriptor);
    }

    PluginSet {
        plugins: by_name.into_values().collect(),
        errors,
    }
}

/// Immediate subdirectories of `dir` that are plugin directories. Hidden
/// directories (staging areas, `.git`) are skipped.
pub(crate) fn plugin_children(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| manifest::manifest_path(p).is_some())
        .collect();
    out.sort();
    out
}

/// The manifest to use when a plugin directory has no plugin.json: a
/// marketplace entry, or the entry a git install stored in its receipt.
#[derive(Debug, Clone)]
pub(crate) struct ManifestFallback {
    /// The manifest document (an object with `name`), canonical.
    pub value: Value,
    /// Component fields the catalog entry declares, reported as ignored when
    /// the plugin has its own plugin.json.
    pub entry_components: Vec<String>,
    /// The entry says `"strict": false`.
    pub non_strict: bool,
}

impl ManifestFallback {
    pub fn from_entry(entry: &catalog::CatalogEntry) -> Self {
        Self {
            value: entry.manifest_value(),
            entry_components: entry.component_fields(),
            non_strict: entry.is_non_strict(),
        }
    }
}

/// The `catalogEntry` a git install stored in its receipt, if any.
pub(crate) fn receipt_manifest(root: &Path) -> Option<Value> {
    install::read_receipt(root)
        .filter(|r| r.get("source").and_then(Value::as_str) == Some("git"))
        .and_then(|r| r.get("catalogEntry").filter(|e| e.is_object()).cloned())
        .map(|e| catalog::canonical_json(&e))
}

/// User plugin directories: those with a plugin.json, plus git installs
/// whose receipt carries the catalog entry as their manifest.
fn user_plugin_dirs(dir: &Path) -> Vec<(PathBuf, Option<ManifestFallback>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, Option<ManifestFallback>)> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter_map(|p| {
            let fallback = receipt_manifest(&p).map(|value| ManifestFallback {
                value,
                entry_components: Vec::new(),
                non_strict: false,
            });
            (manifest::manifest_path(&p).is_some() || fallback.is_some()).then_some((p, fallback))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Plugin roots a marketplace provides in place: its catalog's relative
/// entries (a directory without plugin.json takes its manifest from the
/// entry), or every plugin under `<path>/plugins/` when there is no catalog
/// file. Git entries are installed separately; unsupported entries are
/// listed by the service; invalid entries are reported here.
#[allow(clippy::type_complexity)]
fn marketplace_plugins(
    market: &MarketplaceRef,
) -> Result<(Vec<(PathBuf, Option<ManifestFallback>)>, Vec<String>), String> {
    if !market.path.is_dir() {
        return Err(match &market.kind {
            MarketplaceKind::Directory => {
                format!(
                    "marketplace '{}' not found at {}",
                    market.id,
                    market.path.display()
                )
            }
            MarketplaceKind::Git { .. } => format!(
                "marketplace '{}' is not cloned yet; run `coda plugin marketplace update {}`",
                market.id, market.id
            ),
        });
    }
    let catalog = catalog::read(&market.path, market.locality())
        .map_err(|e| format!("marketplace '{}': {e}", market.id))?;
    let Some(catalog) = catalog else {
        let mut roots = plugin_children(&market.path.join("plugins"));
        if roots.is_empty() && manifest::manifest_path(&market.path).is_some() {
            roots.push(market.path.clone());
        }
        return Ok((roots.into_iter().map(|r| (r, None)).collect(), Vec::new()));
    };
    let mut roots = Vec::new();
    let mut problems = Vec::new();
    for entry in &catalog.entries {
        let name = &entry.name;
        match &entry.source {
            catalog::EntrySource::Relative(_) => {
                match entry.relative_root(&market.path).expect("relative entry") {
                    Ok(root) if root.is_dir() => {
                        roots.push((root, Some(ManifestFallback::from_entry(entry))))
                    }
                    Ok(root) => problems.push(format!(
                        "marketplace '{}': plugin '{name}' not found at {}",
                        market.id,
                        root.display()
                    )),
                    Err(e) => {
                        problems.push(format!("marketplace '{}': plugin '{name}': {e}", market.id))
                    }
                }
            }
            catalog::EntrySource::Invalid { reason, .. } => problems.push(format!(
                "marketplace '{}': plugin '{name}': {reason}",
                market.id
            )),
            catalog::EntrySource::Git { .. } | catalog::EntrySource::Unsupported { .. } => {}
        }
    }
    Ok((roots, problems))
}

/// The note on a plugin whose manifest is its catalog entry.
pub const ENTRY_MANIFEST_NOTE: &str = "manifest taken from the marketplace entry";

/// Reported when a catalog entry declares components for a plugin that has
/// its own plugin.json.
pub const ENTRY_COMPONENTS_IGNORED: &str =
    "catalog entry component fields are ignored when plugin.json exists";

/// Reported when such an entry also says `"strict": false`, under which
/// Claude Code would treat the overlap as a conflict.
pub const NON_STRICT_NOT_ENFORCED: &str =
    "strict:false catalog entry conflicts are not enforced by Coda; plugin.json is used";

fn load_descriptor(
    root: &Path,
    source: PluginSource,
    settings: &PluginSettings,
    fallback: Option<&ManifestFallback>,
) -> PluginDescriptor {
    let root = canonical(root);
    let dir_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut descriptor = PluginDescriptor {
        name: dir_name,
        version: None,
        description: None,
        root: root.clone(),
        source,
        manifest: None,
        manifest_bytes: Vec::new(),
        enabled: false,
        errors: Vec::new(),
        notes: Vec::new(),
        unsupported: Vec::new(),
        skill_dirs: Vec::new(),
        command_dirs: Vec::new(),
        agent_dirs: Vec::new(),
        exec: Vec::new(),
    };
    let loaded = match manifest::load(&root) {
        Some(result) => {
            if let Some(fb) = fallback.filter(|f| !f.entry_components.is_empty()) {
                descriptor.unsupported.push(format!(
                    "{ENTRY_COMPONENTS_IGNORED}: {}",
                    fb.entry_components.join(", ")
                ));
                if fb.non_strict {
                    descriptor.unsupported.push(NON_STRICT_NOT_ENFORCED.into());
                }
            }
            Some(result)
        }
        None => fallback.map(|fb| {
            descriptor.notes.push(ENTRY_MANIFEST_NOTE.into());
            let bytes = serde_json::to_vec(&fb.value).unwrap_or_default();
            manifest::parse(&fb.value).map(|m| (m, bytes))
        }),
    };
    match loaded {
        Some(Ok((m, bytes))) => {
            descriptor.name = m.name.clone();
            descriptor.version = m.version.clone();
            descriptor.description = m.description.clone();
            descriptor.skill_dirs =
                component_dirs(&root, "skills", &m.skills, &mut descriptor.errors);
            descriptor.command_dirs =
                component_dirs(&root, "commands", &m.commands, &mut descriptor.errors);
            descriptor.agent_dirs =
                component_dirs(&root, "agents", &m.agents, &mut descriptor.errors);
            descriptor.exec = components::exec_components(
                &root,
                &m,
                &mut descriptor.errors,
                &mut descriptor.unsupported,
            );
            descriptor.manifest = Some(m);
            descriptor.manifest_bytes = bytes;
        }
        Some(Err(e)) => descriptor.errors.push(e),
        None => descriptor.errors.push("no plugin.json found".into()),
    }
    descriptor.enabled = settings.is_enabled(&descriptor.name, &descriptor.source);
    descriptor
}

/// The default directory plus the declared ones, existing and contained only.
fn component_dirs(
    root: &Path,
    default: &str,
    declared: &[String],
    errors: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let default_dir = root.join(default);
    if default_dir.is_dir() {
        dirs.push(canonical(&default_dir));
    }
    for rel in declared {
        match manifest::resolve_contained(root, rel) {
            Ok(dir) if dir.is_dir() => {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            Ok(_) => errors.push(format!("{default} path not found: {rel}")),
            Err(e) => errors.push(e),
        }
    }
    dirs
}

/// `canonicalize` without the Windows verbatim (`\\?\C:\`) prefix, which
/// would leak into prompts and break `cmd.exe`. Falls back to the input.
pub fn canonical(path: &Path) -> PathBuf {
    let Ok(c) = path.canonicalize() else {
        return path.to_path_buf();
    };
    let s = c.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(rest);
        }
    }
    c
}

/// A temp file next to `path`, unique per call so concurrent writers (other
/// processes included) never share one.
pub(crate) fn temp_path(path: &Path) -> PathBuf {
    path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()))
}

/// Writes `value` as pretty JSON to a unique temp file, then renames it over
/// `path`. The temp file is removed when the write or rename fails.
pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    let tmp = temp_path(path);
    let result = std::fs::write(
        &tmp,
        serde_json::to_string_pretty(value).unwrap_or_default(),
    )
    .and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Expands `${CLAUDE_PLUGIN_ROOT}` and `${CODA_PLUGIN_ROOT}`.
pub fn expand_root(text: &str, root: &Path) -> String {
    let root = root.to_string_lossy();
    text.replace("${CLAUDE_PLUGIN_ROOT}", &root)
        .replace("${CODA_PLUGIN_ROOT}", &root)
}

/// The `plugins/list` item for one plugin.
pub fn inventory_item(
    plugin: &PluginDescriptor,
    components: Value,
    trust: &str,
    pending: &[String],
) -> Value {
    json!({
        "name": plugin.name,
        "version": plugin.version,
        "description": plugin.description,
        "source": plugin.source.label(),
        "root": plugin.root.to_string_lossy(),
        "enabled": plugin.enabled,
        "trusted": pending.is_empty(),
        "trust": trust,
        "isExternal": false,
        "components": components,
        "pendingApproval": pending,
        "notes": plugin.notes,
        "errors": plugin.errors,
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    pub fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A Claude-layout plugin with one skill and one agent.
    pub fn plugin(dir: &Path, name: &str) {
        write(
            &dir.join(".claude-plugin/plugin.json"),
            &format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
        );
        write(
            &dir.join("skills/review/SKILL.md"),
            &format!("---\nname: review\ndescription: review from {name}\n---\nBody of {name}\n"),
        );
        write(
            &dir.join("agents/skeptic.md"),
            "---\nname: skeptic\ndescription: doubts\n---\nYou doubt.\n",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{plugin, write};
    use super::*;

    fn settings() -> PluginSettings {
        PluginSettings::default()
    }

    #[test]
    fn json_files_are_written_through_a_unique_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert_ne!(temp_path(&path), temp_path(&path));
        assert!(temp_path(&path).starts_with(dir.path()));
        write_json_atomic(&path, &json!({"a": 1})).unwrap();
        write_json_atomic(&path, &json!({"a": 2})).unwrap();
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["a"], 2);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn missing_roots_yield_nothing() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let set = discover_plugins(ws.path(), home.path(), &settings());
        assert!(set.plugins.is_empty());
        assert!(set.errors.is_empty());
    }

    #[test]
    fn every_source_is_discovered_and_labelled() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        plugin(&home.path().join("plugins/u"), "user-one");
        plugin(&ws.path().join(".coda/plugins/p"), "project-one");
        plugin(&elsewhere.path().join("direct"), "path-one");
        plugin(&elsewhere.path().join("bundle/inner"), "path-two");
        plugin(&elsewhere.path().join("market/plugins/m"), "market-one");

        let mut s = settings();
        s.paths = vec![
            elsewhere.path().join("direct"),
            elsewhere.path().join("bundle"),
        ];
        s.marketplaces = vec![MarketplaceRef {
            id: "local".into(),
            kind: MarketplaceKind::Directory,
            path: elsewhere.path().join("market"),
            git_ref: None,
            legacy: false,
        }];
        let set = discover_plugins(ws.path(), home.path(), &s);
        let labels: Vec<(String, String, bool)> = set
            .plugins
            .iter()
            .map(|p| (p.name.clone(), p.source.label(), p.enabled))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("market-one".into(), "marketplace:local".into(), false),
                ("path-one".into(), "path".into(), true),
                ("path-two".into(), "path".into(), true),
                ("project-one".into(), "project".into(), true),
                ("user-one".into(), "user".into(), true),
            ]
        );
        let user = set.find("user-one").unwrap();
        assert_eq!(user.skill_dirs.len(), 1);
        assert_eq!(user.agent_dirs.len(), 1);
        assert!(set.errors.is_empty(), "{:?}", set.errors);
    }

    #[test]
    fn a_marketplace_catalogue_lists_relative_sources_only() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/sec"), "security-review");
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"m","plugins":[
                {"name":"security-review","source":"./plugins/sec"},
                {"name":"remote","source":{"source":"github","repo":"o/r"}},
                {"name":"escape","source":"../outside"}
            ]}"#,
        );
        let mut s = settings();
        s.enabled.insert("security-review".into(), true);
        s.marketplaces = vec![MarketplaceRef {
            id: "m".into(),
            kind: MarketplaceKind::Directory,
            path: m.path().into(),
            git_ref: None,
            legacy: false,
        }];
        let set = discover_plugins(ws.path(), home.path(), &s);
        assert_eq!(set.plugins.len(), 1);
        assert!(set.plugins[0].enabled);
        assert_eq!(set.errors.len(), 1, "{:?}", set.errors);
        assert!(set.errors[0].contains("'escape'"), "{:?}", set.errors);
    }

    fn market_ref(id: &str, path: &Path) -> MarketplaceRef {
        MarketplaceRef {
            id: id.into(),
            kind: MarketplaceKind::Directory,
            path: path.into(),
            git_ref: None,
            legacy: false,
        }
    }

    /// GitHub Copilot catalogs may omit plugin.json: the entry is the manifest.
    #[test]
    fn a_catalog_entry_without_plugin_json_is_its_own_manifest() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let m = tempfile::tempdir().unwrap();
        write(
            &m.path().join("plugins/spark/skills/app/SKILL.md"),
            "---\nname: app\ndescription: d\n---\nbody\n",
        );
        let catalog = m.path().join(".github/plugin/marketplace.json");
        let entry = |version: &str| {
            format!(
                r#"{{"name":"c","plugins":[{{"name":"spark","source":"./plugins/spark",
                    "version":"{version}","skills":["./skills/spark"],"category":"x"}}]}}"#
            )
        };
        write(&catalog, &entry("1.0.0"));
        let mut s = settings();
        s.marketplaces = vec![market_ref("c", m.path())];
        let set = discover_plugins(ws.path(), home.path(), &s);
        let spark = set.find("spark").expect("discovered");
        assert!(spark.manifest.is_some());
        assert_eq!(spark.version.as_deref(), Some("1.0.0"));
        assert_eq!(spark.skill_dirs.len(), 1, "the default skills dir");
        assert!(spark
            .notes
            .iter()
            .any(|n| n.contains("manifest taken from the marketplace entry")));
        assert!(
            spark.errors.iter().any(|e| e.contains("./skills/spark")),
            "{:?}",
            spark.errors
        );
        let bytes = spark.manifest_bytes.clone();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["name"], "spark");
        assert!(doc.get("category").is_none());

        write(&catalog, &entry("1.0.1"));
        let set = discover_plugins(ws.path(), home.path(), &s);
        assert_ne!(set.find("spark").unwrap().manifest_bytes, bytes);
    }

    #[test]
    fn entry_component_fields_are_reported_when_plugin_json_exists() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/a"), "a");
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"m","plugins":[{"name":"a","source":"./plugins/a","commands":["./x"]}]}"#,
        );
        let mut s = settings();
        s.marketplaces = vec![market_ref("m", m.path())];
        let set = discover_plugins(ws.path(), home.path(), &s);
        let a = set.find("a").unwrap();
        assert!(
            a.unsupported.iter().any(|u| u
                .contains("catalog entry component fields are ignored when plugin.json exists")
                && u.contains("commands")),
            "{:?}",
            a.unsupported
        );
        assert!(a.notes.is_empty(), "{:?}", a.notes);
        assert!(
            !a.unsupported.iter().any(|u| u.contains("strict:false")),
            "{:?}",
            a.unsupported
        );

        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"m","plugins":[{"name":"a","source":"./plugins/a","strict":false,"commands":["./x"]}]}"#,
        );
        let set = discover_plugins(ws.path(), home.path(), &s);
        let a = set.find("a").unwrap();
        assert!(
            a.unsupported.iter().any(|u| u
                == "strict:false catalog entry conflicts are not enforced by Coda; plugin.json is used"),
            "{:?}",
            a.unsupported
        );
    }

    /// A git install of an entry without plugin.json keeps the entry in its
    /// receipt; discovery uses it as the manifest.
    #[test]
    fn a_user_plugin_may_take_its_manifest_from_its_receipt() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("plugins/spark");
        write(
            &root.join("skills/app/SKILL.md"),
            "---\nname: app\ndescription: d\n---\nbody\n",
        );
        write(
            &root.join(install::RECEIPT_FILE),
            r#"{"source":"git","url":"u","catalogEntry":{"name":"spark","version":"2.0.0"}}"#,
        );
        write(&home.path().join("plugins/stray/README.md"), "not a plugin");
        let set = discover_plugins(ws.path(), home.path(), &settings());
        assert_eq!(set.plugins.len(), 1, "{:?}", set.plugins);
        let spark = set.find("spark").unwrap();
        assert!(spark.is_active());
        assert_eq!(spark.version.as_deref(), Some("2.0.0"));
        assert_eq!(spark.skill_dirs.len(), 1);
    }

    #[test]
    fn a_later_source_replaces_an_earlier_one_visibly() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        plugin(&home.path().join("plugins/a"), "same");
        plugin(&ws.path().join(".coda/plugins/a"), "same");
        let set = discover_plugins(ws.path(), home.path(), &settings());
        assert_eq!(set.plugins.len(), 1);
        assert_eq!(set.plugins[0].source, PluginSource::Project);
        assert!(set.plugins[0].notes[0].contains("overrides the user plugin"));
    }

    #[test]
    fn a_malformed_plugin_does_not_hide_the_others() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        plugin(&home.path().join("plugins/good"), "good");
        write(
            &home.path().join("plugins/bad/.claude-plugin/plugin.json"),
            "{ nope",
        );
        let set = discover_plugins(ws.path(), home.path(), &settings());
        assert_eq!(set.plugins.len(), 2);
        let bad = set.find("bad").unwrap();
        assert!(!bad.is_active());
        assert!(bad.errors[0].contains("invalid plugin.json"));
        assert!(set.find("good").unwrap().is_active());
    }

    #[test]
    fn traversal_in_a_component_path_is_rejected_without_dropping_the_plugin() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("plugins/t");
        plugin(&root, "t");
        write(
            &root.join(".claude-plugin/plugin.json"),
            r#"{"name":"t","skills":["../../x"]}"#,
        );
        let set = discover_plugins(ws.path(), home.path(), &settings());
        let t = set.find("t").unwrap();
        assert!(
            t.errors.iter().any(|e| e.contains("escapes")),
            "{:?}",
            t.errors
        );
        assert_eq!(t.skill_dirs.len(), 1, "the default skills dir still loads");
    }

    #[test]
    fn missing_settings_paths_are_reported() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut s = settings();
        s.paths = vec![home.path().join("nope")];
        let set = discover_plugins(ws.path(), home.path(), &s);
        assert!(set.errors[0].contains("plugin path not found"));
    }

    #[test]
    fn root_variables_are_expanded() {
        let root = Path::new("C:/p");
        assert_eq!(
            expand_root("${CLAUDE_PLUGIN_ROOT}/a ${CODA_PLUGIN_ROOT}", root),
            "C:/p/a C:/p"
        );
    }
}
