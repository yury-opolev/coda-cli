//! Marketplace catalogs (`marketplace.json`).
//!
//! A catalog lives at `.claude-plugin/marketplace.json` (Claude Code) or
//! `.github/plugin/marketplace.json` (GitHub Copilot CLI). Each entry names a
//! plugin and where it comes from:
//!
//! * a relative directory (`./plugins/x`; a bare `x` is resolved under
//!   `metadata.pluginRoot`; `.` is the marketplace root itself);
//! * a git repository: `{source:"github", repo}`, `{source:"url", url}`,
//!   `{source:"git-subdir", url, path}` or `{source:"git", url}`, each with
//!   an optional `ref`, a pinned `sha` (wins over `ref`) and a `path`;
//! * anything else (`npm`, `pip`, `archive`, `command`, …), which Coda
//!   reports by name and never installs.
//!
//! Every entry is classified on its own: one bad entry never fails the
//! catalog. Only an unreadable or malformed catalog file is an error.

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::install;

/// Catalog locations, in lookup order.
pub const CATALOG_PATHS: &[&str] = &[
    ".claude-plugin/marketplace.json",
    ".github/plugin/marketplace.json",
];

/// Entry keys that describe the entry itself rather than the plugin.
const ENTRY_ONLY_KEYS: &[&str] = &[
    "name",
    "source",
    "strict",
    "category",
    "tags",
    "displayName",
];

/// Entry keys that declare components. Claude Code merges them into an
/// existing `plugin.json`; Coda does not.
const COMPONENT_KEYS: &[&str] = &[
    "skills",
    "commands",
    "agents",
    "hooks",
    "mcpServers",
    "lspServers",
    "outputStyles",
];

/// A parsed catalog.
#[derive(Debug, Clone)]
pub struct Catalog {
    /// The catalog file.
    pub path: PathBuf,
    /// The catalog `name`, when present and non-empty.
    pub name: Option<String>,
    /// `metadata.pluginRoot`, prepended to bare relative sources.
    pub plugin_root: Option<String>,
    pub entries: Vec<CatalogEntry>,
}

impl Catalog {
    /// The entry named `name` (ASCII case-insensitive).
    pub fn entry(&self, name: &str) -> Option<&CatalogEntry> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }
}

/// One `plugins[]` entry.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    /// The entry `name` (`?` when missing).
    pub name: String,
    /// The entry exactly as written.
    pub raw: Value,
    pub source: EntrySource,
    /// The plugin manifest fields the entry carries (an object).
    pub manifest_fields: Value,
}

impl CatalogEntry {
    /// The manifest this entry describes: its manifest fields plus `name`,
    /// used when the plugin directory has no `plugin.json`.
    pub fn manifest_value(&self) -> Value {
        let mut obj = self
            .manifest_fields
            .as_object()
            .cloned()
            .unwrap_or_default();
        obj.insert("name".into(), Value::String(self.name.clone()));
        canonical_json(&Value::Object(obj))
    }

    /// Component fields the entry declares (sorted).
    pub fn component_fields(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .manifest_fields
            .as_object()
            .map(|o| {
                o.keys()
                    .filter(|k| COMPONENT_KEYS.contains(&k.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        keys.sort();
        keys
    }

    /// The plugin directory of a relative entry inside `market_root`.
    pub fn relative_root(&self, market_root: &Path) -> Option<Result<PathBuf, String>> {
        match &self.source {
            EntrySource::Relative(rel) => {
                Some(super::manifest::resolve_contained(market_root, rel))
            }
            _ => None,
        }
    }
}

/// Where a catalog entry's plugin comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrySource {
    /// A directory inside the marketplace (already joined with
    /// `pluginRoot`; `.` for the marketplace root).
    Relative(String),
    /// A git repository.
    Git {
        url: String,
        git_ref: Option<String>,
        /// A full 40-hex commit; wins over `git_ref`.
        sha: Option<String>,
        /// The plugin's directory inside the repository.
        subdir: Option<String>,
        /// `github`, `url`, `git-subdir` or `git`.
        kind: &'static str,
    },
    /// A source type Coda does not install (`npm`, `command`, …).
    Unsupported { kind: String, reason: String },
    /// A known source type with an unusable value (a `..` path, a bad
    /// `sha`, a missing `url`, …). `kind` is the declared type.
    Invalid { kind: String, reason: String },
}

impl EntrySource {
    /// The wire `sourceKind`: `relative`, `github`, `url`, `git-subdir`,
    /// `git` or `unsupported:<type>`.
    pub fn kind_label(&self) -> String {
        match self {
            EntrySource::Relative(_) => "relative".into(),
            EntrySource::Git { kind, .. } => (*kind).into(),
            EntrySource::Unsupported { kind, .. } => format!("unsupported:{kind}"),
            EntrySource::Invalid { kind, .. } => kind.clone(),
        }
    }

    /// Why Coda cannot install this entry; `None` when it can.
    pub fn reason(&self) -> Option<&str> {
        match self {
            EntrySource::Unsupported { reason, .. } | EntrySource::Invalid { reason, .. } => {
                Some(reason)
            }
            _ => None,
        }
    }
}

/// The catalog file of `dir`, if it has one.
pub fn catalog_path(dir: &Path) -> Option<PathBuf> {
    CATALOG_PATHS
        .iter()
        .map(|rel| dir.join(rel))
        .find(|p| p.is_file())
}

/// Reads the catalog of `dir`. `Ok(None)` when there is no catalog file;
/// `Err` when the file is unreadable, not JSON, or has no `plugins` array.
pub fn read(dir: &Path) -> Result<Option<Catalog>, String> {
    let Some(path) = catalog_path(dir) else {
        return Ok(None);
    };
    let mut text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if let Some(target) = symlink_placeholder(dir, &path, &text)? {
        text = std::fs::read_to_string(&target)
            .map_err(|e| format!("cannot read {}: {e}", target.display()))?;
    }
    let doc: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid marketplace.json: {e}"))?;
    parse(path, &doc).map(Some)
}

/// A git symlink checked out as a plain file (Windows without symlink
/// support) holds only its relative target. Returns that target when `text`
/// looks like one and names a file inside `dir`; refuses targets outside.
fn symlink_placeholder(dir: &Path, path: &Path, text: &str) -> Result<Option<PathBuf>, String> {
    let target = text.trim();
    if target.is_empty() || target.contains(['\n', '{', '[']) || !target.ends_with(".json") {
        return Ok(None);
    }
    let parent = path.parent().unwrap_or(dir);
    let rel = parent
        .strip_prefix(dir)
        .unwrap_or(Path::new(""))
        .join(target);
    let resolved = super::manifest::resolve_contained(dir, &rel.to_string_lossy())
        .map_err(|e| format!("{} links outside the marketplace: {e}", path.display()))?;
    Ok(resolved.is_file().then_some(resolved))
}

/// Parses a catalog document read from `path`.
pub fn parse(path: PathBuf, doc: &Value) -> Result<Catalog, String> {
    let plugins = doc
        .get("plugins")
        .and_then(Value::as_array)
        .ok_or_else(|| "marketplace.json has no `plugins` array".to_owned())?;
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned);
    let plugin_root = doc
        .get("metadata")
        .and_then(|m| m.get("pluginRoot"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned);
    let entries = plugins
        .iter()
        .map(|raw| parse_entry(raw, plugin_root.as_deref()))
        .collect();
    Ok(Catalog {
        path,
        name,
        plugin_root,
        entries,
    })
}

fn parse_entry(raw: &Value, plugin_root: Option<&str>) -> CatalogEntry {
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("?")
        .to_owned();
    let manifest_fields: Map<String, Value> = raw
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(k, _)| !ENTRY_ONLY_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    let source = match raw.get("source") {
        Some(Value::String(s)) => relative_source(s, plugin_root),
        Some(Value::Object(o)) => object_source(o),
        _ => EntrySource::Invalid {
            kind: "unsupported:missing".into(),
            reason: "the catalog entry has no usable `source`".into(),
        },
    };
    CatalogEntry {
        name,
        raw: raw.clone(),
        source,
        manifest_fields: Value::Object(manifest_fields),
    }
}

fn relative_source(source: &str, plugin_root: Option<&str>) -> EntrySource {
    let s = source.trim();
    let invalid = |reason: String| EntrySource::Invalid {
        kind: "relative".into(),
        reason,
    };
    if s.is_empty() {
        return invalid("the catalog entry has an empty `source`".into());
    }
    let explicit = s == "." || s.starts_with("./") || s.starts_with(".\\");
    let joined = match plugin_root {
        Some(base) if !explicit => format!("{}/{s}", base.trim_end_matches(['/', '\\'])),
        _ => s.to_owned(),
    };
    match check_relative(&joined) {
        Ok(()) => EntrySource::Relative(joined),
        Err(e) => invalid(e),
    }
}

/// A relative path with no `..` component and no root.
fn check_relative(rel: &str) -> Result<(), String> {
    let p = Path::new(rel);
    if p.is_absolute() || p.has_root() || rel.starts_with('/') || rel.starts_with('\\') {
        return Err(format!("path must be relative to the marketplace: {rel}"));
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => return Err(format!("path must not contain '..': {rel}")),
            _ => return Err(format!("path must be relative to the marketplace: {rel}")),
        }
    }
    if rel.split(['/', '\\']).any(|c| c == "..") {
        return Err(format!("path must not contain '..': {rel}"));
    }
    Ok(())
}

fn object_source(o: &Map<String, Value>) -> EntrySource {
    let kind = o.get("source").and_then(Value::as_str).unwrap_or("").trim();
    let text = |k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let git_kind: &'static str = match kind {
        "github" => "github",
        "url" => "url",
        "git-subdir" => "git-subdir",
        "git" => "git",
        "npm" | "pip" => {
            return EntrySource::Unsupported {
                kind: kind.into(),
                reason: format!(
                    "{kind} sources are not supported by Coda; install the package's plugin \
                     directory as a path or git source"
                ),
            }
        }
        "" => {
            return EntrySource::Invalid {
                kind: "unsupported:missing".into(),
                reason: "the catalog entry source has no `source` type".into(),
            }
        }
        other => {
            return EntrySource::Unsupported {
                kind: other.into(),
                reason: format!("catalog source type '{other}' is not supported by Coda"),
            }
        }
    };
    let invalid = |reason: String| EntrySource::Invalid {
        kind: git_kind.into(),
        reason,
    };
    let url = match git_kind {
        "github" => match text("repo") {
            Some(repo) if install::is_github_shorthand(&repo) => install::github_url(&repo),
            Some(repo) => return invalid(format!("`repo` must be owner/repo, not '{repo}'")),
            None => return invalid("a github source needs `repo` (owner/repo)".into()),
        },
        _ => match text("url") {
            Some(url) if url.starts_with('-') => {
                return invalid(format!("invalid git URL '{url}'"))
            }
            Some(url) if git_kind == "git-subdir" && install::is_github_shorthand(&url) => {
                install::github_url(&url)
            }
            Some(url) => url,
            None => return invalid(format!("a {git_kind} source needs `url`")),
        },
    };
    let git_ref = text("ref");
    if let Some(r) = git_ref.as_deref().filter(|r| r.starts_with('-')) {
        return invalid(format!("invalid git ref '{r}'"));
    }
    let sha = text("sha");
    if let Some(s) = sha.as_deref().filter(|s| !install::is_full_sha(s)) {
        return invalid(format!(
            "`sha` must be a full 40-character commit hash, not '{s}'"
        ));
    }
    let subdir = match text("path") {
        Some(p) => {
            if let Err(e) = check_relative(&p) {
                return invalid(e);
            }
            let trimmed = p.trim_start_matches("./").trim_end_matches(['/', '\\']);
            (!trimmed.is_empty() && trimmed != ".").then(|| trimmed.to_owned())
        }
        None => None,
    };
    if git_kind == "git-subdir" && subdir.is_none() {
        return invalid("a git-subdir source needs `path`".into());
    }
    EntrySource::Git {
        url,
        git_ref,
        sha: sha.map(|s| s.to_ascii_lowercase()),
        subdir,
        kind: git_kind,
    }
}

/// `v` with object keys sorted recursively, so its serialization is stable.
pub fn canonical_json(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonical_json(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHA: &str = "99f40fddc9a3945daac1137a3298822f86c09861";

    fn source_of(entry: Value) -> EntrySource {
        parse_entry(&entry, None).source
    }

    #[test]
    fn the_claude_catalog_is_preferred_over_the_copilot_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(dir.path()).unwrap().is_none());
        let gh = dir.path().join(".github/plugin/marketplace.json");
        std::fs::create_dir_all(gh.parent().unwrap()).unwrap();
        std::fs::write(&gh, r#"{"name":"copilot","plugins":[]}"#).unwrap();
        assert_eq!(
            read(dir.path()).unwrap().unwrap().name.as_deref(),
            Some("copilot")
        );
        let cl = dir.path().join(".claude-plugin/marketplace.json");
        std::fs::create_dir_all(cl.parent().unwrap()).unwrap();
        std::fs::write(&cl, r#"{"name":"claude","plugins":[]}"#).unwrap();
        assert_eq!(
            read(dir.path()).unwrap().unwrap().name.as_deref(),
            Some("claude")
        );
    }

    /// On Windows without symlink support git checks a symlink out as a
    /// file holding its target (github/copilot-plugins links
    /// `.claude-plugin/marketplace.json` to the `.github` catalog).
    #[test]
    fn a_catalog_symlink_checked_out_as_a_file_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join(".github/plugin/marketplace.json");
        std::fs::create_dir_all(gh.parent().unwrap()).unwrap();
        std::fs::write(&gh, r#"{"name":"copilot","plugins":[]}"#).unwrap();
        let cl = dir.path().join(".claude-plugin/marketplace.json");
        std::fs::create_dir_all(cl.parent().unwrap()).unwrap();
        std::fs::write(&cl, "../.github/plugin/marketplace.json").unwrap();
        let c = read(dir.path()).unwrap().unwrap();
        assert_eq!(c.name.as_deref(), Some("copilot"));

        std::fs::write(&cl, "../../outside.json").unwrap();
        assert!(read(dir.path()).is_err(), "never leaves the marketplace");
    }

    #[test]
    fn a_broken_catalog_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let cl = dir.path().join(".claude-plugin/marketplace.json");
        std::fs::create_dir_all(cl.parent().unwrap()).unwrap();
        std::fs::write(&cl, "{ nope").unwrap();
        assert!(read(dir.path())
            .unwrap_err()
            .contains("invalid marketplace.json"));
        std::fs::write(&cl, r#"{"name":"x"}"#).unwrap();
        assert!(read(dir.path()).unwrap_err().contains("`plugins`"));
    }

    #[test]
    fn relative_sources_honour_the_plugin_root() {
        let doc = json!({"name":"m","metadata":{"pluginRoot":"./plugins"},"plugins":[
            {"name":"a","source":"a"},
            {"name":"b","source":"./other/b"},
            {"name":"root","source":"./"},
            {"name":"dot","source":"."},
            {"name":"up","source":"../x"},
            {"name":"sneaky","source":"./a/../../x"}
        ]});
        let c = parse(PathBuf::from("m.json"), &doc).unwrap();
        let sources: Vec<EntrySource> = c.entries.iter().map(|e| e.source.clone()).collect();
        assert_eq!(sources[0], EntrySource::Relative("./plugins/a".into()));
        assert_eq!(sources[1], EntrySource::Relative("./other/b".into()));
        assert_eq!(sources[2], EntrySource::Relative("./".into()));
        assert_eq!(sources[3], EntrySource::Relative(".".into()));
        for bad in &sources[4..] {
            assert!(
                matches!(bad, EntrySource::Invalid { kind, reason } if kind == "relative" && reason.contains("..")),
                "{bad:?}"
            );
        }
        assert_eq!(c.entry("A").unwrap().name, "a");
    }

    #[test]
    fn git_sources_are_normalised() {
        assert_eq!(
            source_of(
                json!({"name":"w","source":{"source":"github","repo":"microsoft/work-iq","path":"plugins/workiq"}})
            ),
            EntrySource::Git {
                url: "https://github.com/microsoft/work-iq.git".into(),
                git_ref: None,
                sha: None,
                subdir: Some("plugins/workiq".into()),
                kind: "github",
            }
        );
        assert_eq!(
            source_of(
                json!({"name":"u","source":{"source":"url","url":"https://x/r.git","sha":SHA.to_uppercase()}})
            ),
            EntrySource::Git {
                url: "https://x/r.git".into(),
                git_ref: None,
                sha: Some(SHA.into()),
                subdir: None,
                kind: "url",
            }
        );
        assert_eq!(
            source_of(
                json!({"name":"s","source":{"source":"git-subdir","url":"o/r","path":"./tools/x/","ref":"main","sha":SHA}})
            ),
            EntrySource::Git {
                url: "https://github.com/o/r.git".into(),
                git_ref: Some("main".into()),
                sha: Some(SHA.into()),
                subdir: Some("tools/x".into()),
                kind: "git-subdir",
            }
        );
    }

    #[test]
    fn invalid_git_sources_are_reported_per_entry() {
        for (entry, needle) in [
            (
                json!({"source":"github","repo":"not-a-shorthand"}),
                "owner/repo",
            ),
            (json!({"source":"url"}), "needs `url`"),
            (
                json!({"source":"url","url":"https://x/r.git","sha":"abc123"}),
                "40-character",
            ),
            (
                json!({"source":"url","url":"https://x/r.git","ref":"--upload-pack=x"}),
                "invalid git ref",
            ),
            (
                json!({"source":"git-subdir","url":"o/r","path":"../x"}),
                "..",
            ),
            (json!({"source":"git-subdir","url":"o/r"}), "needs `path`"),
        ] {
            let source = source_of(json!({"name":"x","source":entry}));
            let EntrySource::Invalid { reason, .. } = &source else {
                panic!("{entry} → {source:?}");
            };
            assert!(reason.contains(needle), "{entry} → {reason}");
        }
    }

    #[test]
    fn other_source_types_are_unsupported_by_name() {
        let npm = source_of(json!({"name":"n","source":{"source":"npm","package":"x"}}));
        assert_eq!(npm.kind_label(), "unsupported:npm");
        assert!(npm
            .reason()
            .unwrap()
            .contains("npm sources are not supported by Coda"));
        let cmd = source_of(json!({"name":"xcode","source":{"source":"command","command":"x"}}));
        assert_eq!(cmd.kind_label(), "unsupported:command");
        assert!(cmd.reason().unwrap().contains("'command'"));
        assert_eq!(
            source_of(json!({"name":"m"})).kind_label(),
            "unsupported:missing"
        );
    }

    #[test]
    fn an_entry_is_also_a_manifest() {
        let entry = parse_entry(
            &json!({"name":"spark","source":"./plugins/spark","version":"1.0.0",
                    "skills":["./skills/spark"],"category":"x","strict":false}),
            None,
        );
        assert_eq!(
            entry.manifest_value(),
            json!({"name":"spark","version":"1.0.0","skills":["./skills/spark"]})
        );
        assert_eq!(entry.component_fields(), vec!["skills"]);
        assert_eq!(
            serde_json::to_string(&canonical_json(&json!({"b":1,"a":{"d":1,"c":2}}))).unwrap(),
            r#"{"a":{"c":2,"d":1},"b":1}"#
        );
    }
}
