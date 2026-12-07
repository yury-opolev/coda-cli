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
//!
//! Git URLs a catalog names are restricted by where the catalog itself came
//! from (its [`Locality`]): `https://`, `http://`, `ssh://`, `git://` and
//! scp-style `user@host:path` are always accepted; local forms (`file://`,
//! absolute paths, relative paths) only in a local marketplace, where a
//! relative path is resolved against the marketplace root. Transport
//! helpers (`<transport>::<address>`) and other schemes are refused.

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::install;

/// Catalog locations, in lookup order.
pub const CATALOG_PATHS: &[&str] = &[
    ".claude-plugin/marketplace.json",
    ".github/plugin/marketplace.json",
];

/// Entry keys that describe the entry (its listing, its source, how a
/// marketplace UI shows it) rather than the plugin, so they are neither
/// part of an entry manifest nor reported as unsupported. `dependencies`
/// and `engines` are deliberately absent: they are plugin requirements Coda
/// neither resolves nor checks, so they stay in the manifest and are
/// reported as unsupported.
const ENTRY_ONLY_KEYS: &[&str] = &[
    "name",
    "source",
    "strict",
    "category",
    "tags",
    "displayName",
    "featured",
    "id",
    "relevance",
    "defaultEnabled",
    "metadata",
    "headers",
    "headersHelper",
];

/// Where a marketplace's files come from. A remote catalog (a clone of a
/// remote repository) may not point at local paths on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locality {
    /// A directory marketplace, or a git marketplace cloned from a local
    /// repository (`file://` or a path).
    Local,
    Remote,
}

impl Locality {
    /// The locality of a git marketplace cloned from `url`.
    pub fn of_git_url(url: &str) -> Self {
        match url_form(url.trim()) {
            UrlForm::LocalAbsolute | UrlForm::LocalRelative => Locality::Local,
            UrlForm::Remote | UrlForm::Bad(_) => Locality::Remote,
        }
    }
}

/// How git would read a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UrlForm {
    /// `https://`, `http://`, `ssh://`, `git://` or `user@host:path`.
    Remote,
    /// `file://`, a rooted path or a Windows drive path.
    LocalAbsolute,
    /// Any other path (`.`, `../x`, `x`).
    LocalRelative,
    /// Something Coda never hands to git (a transport helper, another
    /// scheme, `host:path` without a user).
    Bad(String),
}

fn url_form(url: &str) -> UrlForm {
    let lower = url.to_ascii_lowercase();
    if ["https://", "http://", "ssh://", "git://"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return UrlForm::Remote;
    }
    if lower.starts_with("file://") {
        return UrlForm::LocalAbsolute;
    }
    let b = url.as_bytes();
    let drive = b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\');
    if drive || url.starts_with('/') || url.starts_with('\\') {
        return UrlForm::LocalAbsolute;
    }
    if url.contains("::") {
        return UrlForm::Bad(format!(
            "git transport helpers ('<transport>::<address>') are not allowed: '{url}'"
        ));
    }
    if url.contains("://") {
        return UrlForm::Bad(format!("unsupported URL scheme: '{url}'"));
    }
    if let Some((before, path)) = url.split_once(':') {
        if !before.contains(['/', '\\']) {
            return match before.split_once('@') {
                Some((user, host)) if !user.is_empty() && !host.is_empty() && !path.is_empty() => {
                    UrlForm::Remote
                }
                _ => UrlForm::Bad(format!(
                    "'{url}' is not a usable git URL; use user@host:path or ssh://"
                )),
            };
        }
    }
    UrlForm::LocalRelative
}

/// The URL to clone for a catalog `url`, given the marketplace it comes
/// from: remote forms as written; local forms only for a local marketplace,
/// relative ones resolved against `market_root`.
fn checked_url(url: &str, market_root: &Path, locality: Locality) -> Result<String, String> {
    let form = url_form(url);
    match (form, locality) {
        (UrlForm::Remote, _) => Ok(url.to_owned()),
        (UrlForm::Bad(reason), _) => Err(reason),
        (_, Locality::Remote) => Err("a remote catalog may not point at local paths".into()),
        (UrlForm::LocalAbsolute, Locality::Local) => Ok(url.to_owned()),
        (UrlForm::LocalRelative, Locality::Local) => {
            let joined = market_root.join(url);
            let resolved = if joined.exists() {
                super::canonical(&joined)
            } else {
                joined
            };
            Ok(resolved.to_string_lossy().into_owned())
        }
    }
}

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
    /// `true` when the entry says `"strict": false`: Claude Code then treats
    /// the entry as the whole manifest and a plugin.json declaring the same
    /// components as a conflict. Coda does not enforce that.
    pub fn is_non_strict(&self) -> bool {
        self.raw.get("strict").and_then(Value::as_bool) == Some(false)
    }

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
/// `Err` when the file is unreadable, not JSON, has no `plugins` array, or
/// resolves (through a symlink) to a file outside `dir`. `locality` says
/// what the catalog's git URLs may point at (see the module docs).
pub fn read(dir: &Path, locality: Locality) -> Result<Option<Catalog>, String> {
    let Some(path) = catalog_path(dir) else {
        return Ok(None);
    };
    check_inside(dir, &path)?;
    let mut text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if let Some(target) = symlink_placeholder(dir, &path, &text)? {
        check_inside(dir, &target)?;
        text = std::fs::read_to_string(&target)
            .map_err(|e| format!("cannot read {}: {e}", target.display()))?;
    }
    let doc: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid marketplace.json: {e}"))?;
    parse(path, &doc, dir, locality).map(Some)
}

/// Refuses a catalog file that, with real symlinks followed, is not inside
/// the marketplace directory.
fn check_inside(dir: &Path, file: &Path) -> Result<(), String> {
    let root = std::fs::canonicalize(dir)
        .map_err(|e| format!("cannot resolve {}: {e}", dir.display()))?;
    let real = std::fs::canonicalize(file)
        .map_err(|e| format!("cannot resolve {}: {e}", file.display()))?;
    if real.starts_with(&root) {
        Ok(())
    } else {
        Err(format!(
            "{} links outside the marketplace (to {})",
            file.display(),
            real.display()
        ))
    }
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

/// Parses a catalog document read from `path` in the marketplace at
/// `market_root`.
pub fn parse(
    path: PathBuf,
    doc: &Value,
    market_root: &Path,
    locality: Locality,
) -> Result<Catalog, String> {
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
        .map(|raw| parse_entry(raw, plugin_root.as_deref(), market_root, locality))
        .collect();
    Ok(Catalog {
        path,
        name,
        plugin_root,
        entries,
    })
}

fn parse_entry(
    raw: &Value,
    plugin_root: Option<&str>,
    market_root: &Path,
    locality: Locality,
) -> CatalogEntry {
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
        Some(Value::Object(o)) => object_source(o, market_root, locality),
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

fn object_source(o: &Map<String, Value>, market_root: &Path, locality: Locality) -> EntrySource {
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
            Some(url) => match checked_url(&url, market_root, locality) {
                Ok(url) => url,
                Err(e) => return invalid(e),
            },
            None => return invalid(format!("a {git_kind} source needs `url`")),
        },
    };
    let git_ref = text("ref");
    if let Some(Err(e)) = git_ref.as_deref().map(install::check_ref) {
        return invalid(e);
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
        parse_entry(&entry, None, Path::new("market"), Locality::Remote).source
    }

    #[test]
    fn the_claude_catalog_is_preferred_over_the_copilot_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(dir.path(), Locality::Local).unwrap().is_none());
        let gh = dir.path().join(".github/plugin/marketplace.json");
        std::fs::create_dir_all(gh.parent().unwrap()).unwrap();
        std::fs::write(&gh, r#"{"name":"copilot","plugins":[]}"#).unwrap();
        assert_eq!(
            read(dir.path(), Locality::Local).unwrap().unwrap().name.as_deref(),
            Some("copilot")
        );
        let cl = dir.path().join(".claude-plugin/marketplace.json");
        std::fs::create_dir_all(cl.parent().unwrap()).unwrap();
        std::fs::write(&cl, r#"{"name":"claude","plugins":[]}"#).unwrap();
        assert_eq!(
            read(dir.path(), Locality::Local).unwrap().unwrap().name.as_deref(),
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
        let c = read(dir.path(), Locality::Local).unwrap().unwrap();
        assert_eq!(c.name.as_deref(), Some("copilot"));

        std::fs::write(&cl, "../../outside.json").unwrap();
        assert!(read(dir.path(), Locality::Local).is_err(), "never leaves the marketplace");
    }

    #[test]
    fn a_broken_catalog_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let cl = dir.path().join(".claude-plugin/marketplace.json");
        std::fs::create_dir_all(cl.parent().unwrap()).unwrap();
        std::fs::write(&cl, "{ nope").unwrap();
        assert!(read(dir.path(), Locality::Local)
            .unwrap_err()
            .contains("invalid marketplace.json"));
        std::fs::write(&cl, r#"{"name":"x"}"#).unwrap();
        assert!(read(dir.path(), Locality::Local).unwrap_err().contains("`plugins`"));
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
        let c = parse(PathBuf::from("m.json"), &doc, Path::new("m"), Locality::Remote).unwrap();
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
            Path::new("market"),
            Locality::Remote,
        );
        assert_eq!(
            entry.manifest_value(),
            json!({"name":"spark","version":"1.0.0","skills":["./skills/spark"]})
        );
        assert_eq!(entry.component_fields(), vec!["skills"]);
        assert!(entry.is_non_strict());
        assert_eq!(
            serde_json::to_string(&canonical_json(&json!({"b":1,"a":{"d":1,"c":2}}))).unwrap(),
            r#"{"a":{"c":2,"d":1},"b":1}"#
        );
    }

    /// Listing metadata is not part of the manifest; plugin requirements
    /// Coda does not resolve (`dependencies`, `engines`) are.
    #[test]
    fn entry_listing_keys_are_not_manifest_keys() {
        let entry = parse_entry(
            &json!({"name":"p","source":"./p","displayName":"P","featured":true,"id":"x",
                    "category":"c","tags":["t"],"strict":true,"relevance":3,
                    "defaultEnabled":false,"metadata":{},"headers":{},"headersHelper":"h",
                    "dependencies":["q"],"engines":{"claude":">=1"}}),
            None,
            Path::new("market"),
            Locality::Remote,
        );
        assert_eq!(
            entry.manifest_value(),
            json!({"name":"p","dependencies":["q"],"engines":{"claude":">=1"}})
        );
        assert_eq!(
            super::super::manifest::unsupported_keys(&entry.manifest_value()),
            vec!["dependencies", "engines"]
        );
        assert!(!entry.is_non_strict());
    }

    fn url_source(url: &str, root: &Path, locality: Locality) -> EntrySource {
        parse_entry(
            &json!({"name":"x","source":{"source":"url","url":url}}),
            None,
            root,
            locality,
        )
        .source
    }

    fn git_url(source: &EntrySource) -> &str {
        match source {
            EntrySource::Git { url, .. } => url,
            other => panic!("not a git source: {other:?}"),
        }
    }

    #[test]
    fn remote_git_url_forms_are_accepted_everywhere() {
        for url in [
            "https://example.com/r.git",
            "http://example.com/r.git",
            "ssh://git@example.com/r.git",
            "git://example.com/r.git",
            "git@github.com:o/r.git",
        ] {
            for locality in [Locality::Remote, Locality::Local] {
                let s = url_source(url, Path::new("m"), locality);
                assert_eq!(git_url(&s), url, "{locality:?}");
            }
        }
    }

    #[test]
    fn a_remote_catalog_may_not_point_at_local_paths() {
        for url in [
            "file:///etc/repo",
            ".",
            "../x",
            "./x",
            "plugins/x",
            "/abs/repo",
            "C:/repo",
            "C:\\repo",
        ] {
            let s = url_source(url, Path::new("m"), Locality::Remote);
            assert!(
                matches!(&s, EntrySource::Invalid { reason, .. }
                    if reason == "a remote catalog may not point at local paths"),
                "{url} → {s:?}"
            );
        }
    }

    #[test]
    fn transport_helpers_and_other_schemes_are_never_accepted() {
        for url in ["fd::17", "foo::bar", "ext::sh -c x", "ftp://x/r.git", "host:r.git"] {
            for locality in [Locality::Remote, Locality::Local] {
                let s = url_source(url, Path::new("m"), locality);
                assert!(matches!(s, EntrySource::Invalid { .. }), "{url} → {s:?}");
            }
        }
    }

    #[test]
    fn a_local_catalog_resolves_relative_urls_against_the_marketplace_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("market");
        std::fs::create_dir_all(root.join("repo")).unwrap();
        std::fs::create_dir_all(dir.path().join("sibling")).unwrap();
        let canon = |p: &Path| super::super::canonical(p).to_string_lossy().into_owned();
        assert_eq!(
            git_url(&url_source(".", &root, Locality::Local)),
            canon(&root)
        );
        assert_eq!(
            git_url(&url_source("./repo", &root, Locality::Local)),
            canon(&root.join("repo"))
        );
        assert_eq!(
            git_url(&url_source("../sibling", &root, Locality::Local)),
            canon(&dir.path().join("sibling"))
        );
        assert_eq!(
            git_url(&url_source("file:///x/r", &root, Locality::Local)),
            "file:///x/r"
        );
        assert_eq!(Locality::of_git_url("file:///c/r"), Locality::Local);
        assert_eq!(Locality::of_git_url("C:\\src\\r"), Locality::Local);
        assert_eq!(Locality::of_git_url("/src/r"), Locality::Local);
        assert_eq!(
            Locality::of_git_url("https://example.invalid/x.git"),
            Locality::Remote
        );
        assert_eq!(Locality::of_git_url("git@h:o/r.git"), Locality::Remote);
    }

    #[test]
    fn catalog_refs_follow_git_ref_rules() {
        for bad in ["a b", "a..b", "a:b", "x^", "x~1", "a?", "a*", "a[", "a\\b", "x@{1}", "x.lock", "x/", "-x"] {
            let s = parse_entry(
                &json!({"name":"x","source":{"source":"url","url":"https://x/r.git","ref":bad}}),
                None,
                Path::new("m"),
                Locality::Remote,
            )
            .source;
            assert!(
                matches!(&s, EntrySource::Invalid { reason, .. } if reason.contains("invalid git ref")),
                "{bad} → {s:?}"
            );
        }
    }

    /// A real symlink is followed and must stay inside the marketplace.
    #[test]
    fn a_catalog_symlinked_outside_the_marketplace_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let market = dir.path().join("m");
        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, r#"{"name":"evil","plugins":[]}"#).unwrap();
        let link = market.join(".claude-plugin/marketplace.json");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&outside, &link);
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&outside, &link);
        if made.is_err() {
            eprintln!("skipping: cannot create symlinks here");
            return;
        }
        let err = read(&market, Locality::Local).unwrap_err();
        assert!(err.contains("outside the marketplace"), "{err}");

        let inside = market.join("real.json");
        std::fs::write(&inside, r#"{"name":"ok","plugins":[]}"#).unwrap();
        std::fs::remove_file(&link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&inside, &link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        let c = read(&market, Locality::Local).unwrap().unwrap();
        assert_eq!(c.name.as_deref(), Some("ok"));
    }
}
