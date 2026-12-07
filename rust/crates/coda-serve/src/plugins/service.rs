//! The host-owned plugin management service.
//!
//! [`PluginService`] is the only code that writes plugin settings, approvals,
//! git clones and install receipts. The `coda plugin` CLI, serve RPC handlers
//! and assistant tools all call it, so every client sees the same state and
//! the same rules:
//!
//! * mutations are refused unless the host allows plugin management
//!   (`plugins.management` absent or `"enabled"`; any other value, an
//!   unreadable settings file or `CODA_PLUGIN_MANAGEMENT=disabled` refuse);
//! * mutations are serialised within the process and conflict checks run on
//!   freshly read settings;
//! * legacy settings are migrated (and reported) before any write;
//! * approvals are never implicit: an install reports pending executable
//!   components with their approval keys, and [`PluginService::approve`]
//!   records exactly the keys a client was shown;
//! * nothing is hot-reloaded: results say a new engine is needed.
//!
//! The API is synchronous (git and file I/O); async callers use
//! `spawn_blocking`. It never prompts and never prints.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use coda_proto::messages::WirePluginComponents;
pub use coda_proto::plugins::{
    ApprovalOutcome, CatalogEntryStatus, ManagementPolicy, MarketplaceAddParams,
    MarketplaceSourceKind, MarketplaceStatus, PendingComponent, PluginErrorData, PluginErrorKind,
    PluginInventoryResult, PluginOpResult, PluginOrigin, PluginStatus, ReloadAdvice,
};
use serde_json::{json, Map, Value};

use super::catalog::{self, CatalogEntry, EntrySource};
use super::install;
use super::manifest;
use super::migrate;
use super::settings::{
    expand_home, git_marketplace_dir, MarketplaceKind, MarketplaceRef, PluginSettings,
};
use super::trust::{self, PluginTrustStore};
use super::{canonical, discover_from_settings, PluginDescriptor, PluginSet, PluginSource};

/// Environment variable that disables plugin management on a host.
pub const MANAGEMENT_ENV: &str = "CODA_PLUGIN_MANAGEMENT";

/// Serialises every mutation in this process (settings, approvals, clones),
/// so conflict checks and the writes that follow them cannot interleave.
static MUTATION_LOCK: Mutex<()> = Mutex::new(());

fn mutation_lock() -> MutexGuard<'static, ()> {
    MUTATION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const GIT_HINT: &str = "check the URL and your git credentials; Coda never prompts for credentials";
const RELOAD_REASON: &str = "plugins are discovered when an engine starts";
const RELOAD_HOW: &str = "Start a new engine for this session: `/plugin reload` in the TUI, or \
`session/prepareRestart` then `initialize { restore }` for serve clients; `coda plugin` changes \
apply to engines started afterwards.";

/// A failed plugin operation. `kind` maps onto the JSON-RPC error `data.kind`.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginError {
    pub kind: PluginErrorKind,
    pub message: String,
    pub hint: Option<String>,
}

impl PluginError {
    pub fn new(kind: PluginErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// The JSON-RPC error `data`.
    pub fn data(&self) -> PluginErrorData {
        PluginErrorData {
            kind: self.kind,
            hint: self.hint.clone(),
        }
    }

    fn io(message: impl Into<String>) -> Self {
        Self::new(PluginErrorKind::Io, message)
    }

    fn git(message: impl Into<String>) -> Self {
        Self::new(PluginErrorKind::Git, message).with_hint(GIT_HINT)
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PluginError {}

/// What a running engine loaded at startup, to tell clients whether the
/// on-disk state needs a new engine.
#[derive(Debug, Clone, Default)]
pub struct LoadedSnapshot {
    plugins: BTreeMap<String, LoadedPlugin>,
}

#[derive(Debug, Clone)]
struct LoadedPlugin {
    version: Option<String>,
    root: PathBuf,
    enabled: bool,
    trust: String,
    active: bool,
}

impl LoadedSnapshot {
    pub fn capture(set: &PluginSet, trust: &PluginTrustStore) -> Self {
        let plugins = set
            .plugins
            .iter()
            .map(|p| {
                (
                    p.name.to_ascii_lowercase(),
                    LoadedPlugin {
                        version: p.version.clone(),
                        root: p.root.clone(),
                        enabled: p.enabled,
                        trust: trust.state(p).as_str().to_owned(),
                        active: p.is_active(),
                    },
                )
            })
            .collect();
        Self { plugins }
    }

    /// Whether `name` was active in the engine this snapshot describes.
    fn was_active(&self, name: &str) -> bool {
        self.plugins
            .get(&name.to_ascii_lowercase())
            .is_some_and(|l| l.active)
    }

    /// `(loaded, loaded_version, requires_new_engine)` for `plugin`.
    fn compare(&self, plugin: &PluginDescriptor, trust: &str) -> (bool, Option<String>, bool) {
        match self.plugins.get(&plugin.name.to_ascii_lowercase()) {
            None => (false, None, plugin.is_active()),
            Some(l) => {
                let active = plugin.is_active();
                let differs = l.active != active
                    || l.enabled != plugin.enabled
                    || (active
                        && (l.version != plugin.version
                            || l.root != plugin.root
                            || l.trust != trust));
                (l.active, l.version.clone(), differs)
            }
        }
    }
}

/// The reload advice carried by every mutating result.
pub fn reload_advice(required: bool) -> ReloadAdvice {
    if !required {
        return ReloadAdvice::default();
    }
    ReloadAdvice {
        required: true,
        reason: Some(RELOAD_REASON.to_owned()),
        how: Some(RELOAD_HOW.to_owned()),
    }
}

/// `name@marketplace`, where neither part looks like a path or URL.
pub fn parse_marketplace_ref(source: &str) -> Option<(&str, &str)> {
    let (plugin, market) = source.split_once('@')?;
    let valid = |s: &str| manifest::is_valid_name(s);
    (valid(plugin) && valid(market) && !source.contains('/') && !source.contains('\\'))
        .then_some((plugin, market))
}

/// Manages the plugins and marketplaces of one host (`coda_dir`).
#[derive(Debug, Clone)]
pub struct PluginService {
    coda_dir: PathBuf,
    settings_path: PathBuf,
    workspace: PathBuf,
    loaded: Option<LoadedSnapshot>,
}

impl PluginService {
    pub fn new(coda_dir: PathBuf, workspace: PathBuf) -> Self {
        Self {
            settings_path: coda_dir.join("settings.json"),
            coda_dir,
            workspace,
            loaded: None,
        }
    }

    pub fn with_loaded(mut self, loaded: LoadedSnapshot) -> Self {
        self.loaded = Some(loaded);
        self
    }

    pub fn coda_dir(&self) -> &Path {
        &self.coda_dir
    }

    /// The workspace relative sources of the serve methods resolve against.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Whether this host allows plugin changes. Fails closed: only an absent
    /// `plugins.management` or `"enabled"` allows them.
    pub fn policy(&self) -> ManagementPolicy {
        let disabled = |reason: String| ManagementPolicy {
            enabled: false,
            reason: Some(reason),
        };
        if std::env::var(MANAGEMENT_ENV).is_ok_and(|v| v.trim().eq_ignore_ascii_case("disabled")) {
            return disabled(format!(
                "plugin management is disabled on this host ({MANAGEMENT_ENV}=disabled)"
            ));
        }
        let settings = match self.read_settings() {
            Ok(s) => s,
            Err(e) => {
                return disabled(format!(
                    "plugin management is disabled because the settings cannot be read: {}",
                    e.message
                ))
            }
        };
        match settings.get("plugins").and_then(|p| p.get("management")) {
            None => {}
            Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("enabled") => {}
            Some(other) => {
                return disabled(format!(
                    "plugin management is disabled on this host (`plugins.management` is {other} in {}; only \"enabled\" allows changes)",
                    self.settings_path.display()
                ))
            }
        }
        ManagementPolicy {
            enabled: true,
            reason: None,
        }
    }

    // ── read-only ────────────────────────────────────────────────────────────

    /// Every discovered plugin and registered marketplace. Never writes.
    pub fn inventory(&self) -> Result<PluginInventoryResult, PluginError> {
        let settings = self.read_settings()?;
        let set = self.discover_with(&settings);
        let trust = PluginTrustStore::load(&self.coda_dir);
        let migration = migrate::migrate(&settings, self.read_plugin_state().as_ref());
        Ok(PluginInventoryResult {
            plugins: self.statuses(&set, &trust),
            marketplaces: self.marketplace_statuses(&settings, &set),
            errors: set.errors.clone(),
            management: self.policy(),
            migrations_pending: migration.notes,
        })
    }

    pub fn marketplace_list(&self) -> Result<Vec<MarketplaceStatus>, PluginError> {
        let settings = self.read_settings()?;
        let set = self.discover_with(&settings);
        Ok(self.marketplace_statuses(&settings, &set))
    }

    /// One plugin, including its pending components and their approval keys.
    pub fn status(&self, name: &str) -> Result<PluginStatus, PluginError> {
        let set = self.discover()?;
        find(&set, name)?;
        Ok(self.status_of(&set, name))
    }

    // ── marketplaces ─────────────────────────────────────────────────────────

    /// Registers a directory (read in place), a git URL or a GitHub
    /// `owner/repo` (cloned under `<coda_dir>/marketplaces/<id>`).
    ///
    /// `p.kind` says how to read `source`; without it, path-like sources
    /// (absolute, `.`/`..`/`~`-prefixed or containing `\`) are directories,
    /// git URLs and `owner/repo` are git, and any other existing directory is
    /// a directory.
    pub fn marketplace_add(&self, p: &MarketplaceAddParams) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let source = p.source.trim();
        if source.is_empty() {
            return Err(PluginError::new(
                PluginErrorKind::InvalidParams,
                "give a directory, a git URL or a GitHub owner/repo",
            ));
        }
        let requested_id =
            p.id.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        let settings = self.read_settings()?;
        let registered = self.registered_ids(&settings);
        if let Some(id) = &requested_id {
            check_new_id(id, &registered)?;
        }

        let (id, entry) = match resolve_marketplace_source(source, p.kind)? {
            AddSource::Directory(root) => {
                let catalog_name = validate_marketplace_dir(&root, catalog::Locality::Local)?;
                let fallback = root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let id = pick_id(requested_id, catalog_name, fallback);
                check_new_id(&id, &registered)?;
                let entry = json!({"source": "directory", "path": root.to_string_lossy()});
                (id, entry)
            }
            AddSource::Git { url, hash_ref } => {
                let git_ref = p
                    .git_ref
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .map(str::to_owned)
                    .or(hash_ref);
                if let Some(r) = &git_ref {
                    install::check_ref(r)
                        .map_err(|e| PluginError::new(PluginErrorKind::InvalidParams, e))?;
                }
                let id =
                    self.clone_marketplace(&url, git_ref.as_deref(), requested_id, &registered)?;
                let mut entry = json!({"source": "git", "url": url});
                if let Some(r) = &git_ref {
                    entry["ref"] = Value::String(r.clone());
                }
                (id, entry)
            }
        };

        let is_git = entry["source"] == "git";
        let written = self.edit_settings(|root| {
            // Re-checked on the settings as they are now, right before writing.
            check_new_id(&id, &self.registered_ids(&Value::Object(root.clone())))?;
            object(plugins_object(root)?, "marketplaces").insert(id.clone(), entry);
            Ok(())
        });
        if let Err(e) = written {
            if is_git {
                let _ = std::fs::remove_dir_all(git_marketplace_dir(&self.coda_dir, &id));
            }
            return Err(e);
        }

        let settings = self.read_settings()?;
        let set = self.discover_with(&settings);
        let marketplace = self
            .marketplace_statuses(&settings, &set)
            .into_iter()
            .find(|m| m.id == id);
        let reload = self.marketplace_reload(true, &PluginSet::empty(), &BTreeSet::from([id]));
        Ok(PluginOpResult {
            operation: "marketplaceAdd".into(),
            status: "added".into(),
            marketplace,
            migrated,
            reload,
            ..Default::default()
        })
    }

    /// Clones into a staging directory, validates the catalog, then moves the
    /// checkout into place. Returns the marketplace id.
    fn clone_marketplace(
        &self,
        url: &str,
        git_ref: Option<&str>,
        requested_id: Option<String>,
        registered: &BTreeSet<String>,
    ) -> Result<String, PluginError> {
        let markets_dir = self.coda_dir.join("marketplaces");
        std::fs::create_dir_all(&markets_dir).map_err(|e| {
            PluginError::io(format!("cannot create {}: {e}", markets_dir.display()))
        })?;
        let staging = install::staging_dir(&markets_dir);
        let result = (|| {
            install::clone_ref(url, git_ref, &staging).map_err(PluginError::git)?;
            let catalog_name =
                validate_marketplace_dir(&staging, catalog::Locality::of_git_url(url))?;
            let fallback = url
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\', ':'])
                .next()
                .unwrap_or_default()
                .trim_end_matches(".git")
                .to_owned();
            let id = pick_id(requested_id, catalog_name, fallback);
            check_new_id(&id, registered)?;
            let dest = git_marketplace_dir(&self.coda_dir, &id);
            if dest.exists() {
                return Err(PluginError::new(
                    PluginErrorKind::Conflict,
                    format!("a directory already exists at {}", dest.display()),
                )
                .with_hint("remove it or choose another id"));
            }
            std::fs::rename(&staging, &dest).map_err(|e| {
                PluginError::io(format!("cannot move the checkout into place: {e}"))
            })?;
            Ok(id)
        })();
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result
    }

    /// Fetches git marketplaces (all when `id` is `None`). Directory
    /// marketplaces are read in place and have nothing to update; a git
    /// checkout outside `<coda_dir>/marketplaces` belongs to the user and is
    /// never reset. A batch update continues past failures and reports them
    /// (and what was updated) in `warnings`.
    pub fn marketplace_update(&self, id: Option<&str>) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let settings = self.read_settings()?;
        let (parsed, _) = PluginSettings::from_settings(&settings, &self.coda_dir);
        let before = self.discover_with(&settings);
        let selected: Vec<&MarketplaceRef> = match id {
            Some(id) => vec![find_marketplace(&parsed, id)?],
            None => parsed.marketplaces.iter().collect(),
        };
        let mut warnings = Vec::new();
        let mut ids = BTreeSet::new();
        for m in &selected {
            match &m.kind {
                MarketplaceKind::Git { url } => match self.update_git_marketplace(m, url) {
                    Ok(()) => {
                        if id.is_none() {
                            warnings.push(format!("updated marketplace '{}'", m.id));
                        }
                        ids.insert(m.id.clone());
                    }
                    Err(e) if id.is_none() => {
                        warnings.push(format!("marketplace '{}' was not updated: {e}", m.id))
                    }
                    Err(e) => return Err(e),
                },
                MarketplaceKind::Directory => warnings.push(format!(
                    "marketplace '{}' is a local directory read in place; nothing to update",
                    m.id
                )),
            }
        }
        let changed = !ids.is_empty();

        // Re-evaluate approvals: an update may change executable components.
        let set = self.discover_with(&self.read_settings()?);
        let trust = PluginTrustStore::load(&self.coda_dir);
        let plugins: Vec<PluginStatus> = self
            .statuses(&set, &trust)
            .into_iter()
            .filter(|s| {
                s.enabled
                    && s.source
                        .strip_prefix("marketplace:")
                        .is_some_and(|m| ids.contains(m))
            })
            .collect();
        let approval = aggregate_approval(&plugins);
        let marketplace = id.and_then(|id| {
            self.marketplace_statuses(&self.read_settings().unwrap_or_default(), &set)
                .into_iter()
                .find(|m| m.id == id)
        });
        let status = if !changed {
            "unchanged"
        } else if approval.pending.is_empty() {
            "updated"
        } else {
            "approvalRequired"
        };
        let reload = self.marketplace_reload(changed, &before, &ids);
        Ok(PluginOpResult {
            operation: "marketplaceUpdate".into(),
            status: status.into(),
            plugins,
            marketplace,
            approval: Some(approval),
            warnings,
            migrated,
            reload,
            ..Default::default()
        })
    }

    /// Unregisters a marketplace. Its files are deleted only when they are a
    /// clone this service made: a git entry whose checkout is exactly
    /// `<coda_dir>/marketplaces/<id>`. Anything else is only unregistered.
    pub fn marketplace_remove(&self, id: &str) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let settings = self.read_settings()?;
        let structured = settings
            .get("plugins")
            .and_then(|p| p.get("marketplaces"))
            .and_then(|m| m.get(id))
            .is_some();
        let legacy = settings
            .get("marketplaces")
            .and_then(|m| m.get(id))
            .is_some();
        if !structured && !legacy {
            return Err(unknown_marketplace(id, &self.registered_ids(&settings)));
        }
        let (parsed, _) = PluginSettings::from_settings(&settings, &self.coda_dir);
        let entry = parsed.marketplaces.iter().find(|m| m.id == id).cloned();
        let before = self.discover_with(&settings);
        self.edit_settings(|root| {
            if let Some(m) = root
                .get_mut("plugins")
                .and_then(|p| p.get_mut("marketplaces"))
                .and_then(Value::as_object_mut)
            {
                m.remove(id);
            }
            if let Some(m) = root.get_mut("marketplaces").and_then(Value::as_object_mut) {
                m.remove(id);
                if m.is_empty() {
                    root.remove("marketplaces");
                }
            }
            Ok(())
        })?;
        let mut warnings = Vec::new();
        let clone = git_marketplace_dir(&self.coda_dir, id);
        let ours = manifest::is_safe_dir_name(id)
            && entry.as_ref().is_some_and(|e| {
                matches!(e.kind, MarketplaceKind::Git { .. })
                    && canonical(&e.path) == canonical(&clone)
            });
        let status = if ours {
            if clone.is_dir() {
                if !self.is_exact_clone_dir(&clone, id) {
                    warnings.push(format!(
                        "{} is not exactly the clone of marketplace '{id}'; it was left in place",
                        clone.display()
                    ));
                } else if let Err(e) = std::fs::remove_dir_all(&clone) {
                    warnings.push(format!("cannot delete {}: {e}", clone.display()));
                }
            }
            "removed"
        } else {
            if let Some(e) = entry.as_ref().filter(|e| e.path.exists()) {
                warnings.push(format!(
                    "marketplace '{id}' was unregistered; its files at {} were left in place",
                    e.path.display()
                ));
            }
            "unregistered"
        };
        let reload = self.marketplace_reload(true, &before, &BTreeSet::from([id.to_owned()]));
        Ok(PluginOpResult {
            operation: "marketplaceRemove".into(),
            status: status.into(),
            warnings,
            migrated,
            reload,
            ..Default::default()
        })
    }

    /// `true` when `clone`, resolved, is a directory named exactly `id`
    /// directly inside `<coda_dir>/marketplaces`: nothing else may be deleted.
    fn is_exact_clone_dir(&self, clone: &Path, id: &str) -> bool {
        let resolved = canonical(clone);
        let markets = canonical(&self.coda_dir.join("marketplaces"));
        resolved.parent() == Some(markets.as_path())
            && resolved.file_name() == Some(std::ffi::OsStr::new(id))
    }

    /// `true` when `m` is checked out under `<coda_dir>/marketplaces/`, where
    /// this service may clone and reset it.
    fn is_managed_checkout(&self, m: &MarketplaceRef) -> bool {
        if m.path.components().any(|c| c == Component::ParentDir) {
            return false;
        }
        let markets = lenient_canonical(&self.coda_dir.join("marketplaces"));
        let path = lenient_canonical(&m.path);
        path != markets && path.starts_with(&markets)
    }

    /// Clones a managed git marketplace that is missing; refuses one the
    /// user manages.
    fn ensure_cloned(&self, m: &MarketplaceRef, url: &str) -> Result<bool, PluginError> {
        if m.path.is_dir() {
            return Ok(false);
        }
        if !self.is_managed_checkout(m) {
            return Err(user_checkout(m));
        }
        if let Some(parent) = m.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PluginError::io(format!("cannot create {}: {e}", parent.display())))?;
        }
        install::clone_ref(url, m.git_ref.as_deref(), &m.path).map_err(PluginError::git)?;
        Ok(true)
    }

    /// Clones or fast-forwards (fetch + hard reset) a managed clone whose
    /// `origin` is the configured URL.
    fn update_git_marketplace(&self, m: &MarketplaceRef, url: &str) -> Result<(), PluginError> {
        if !self.is_managed_checkout(m) {
            return Err(user_checkout(m));
        }
        if self.ensure_cloned(m, url)? {
            return Ok(());
        }
        let origin = install::git(Some(&m.path), &["remote", "get-url", "origin"])
            .map_err(PluginError::git)?;
        if !same_origin(&origin, url) {
            return Err(PluginError::new(
                PluginErrorKind::Conflict,
                format!(
                    "the clone of marketplace '{}' at {} tracks {}, not {url}; not updating it",
                    m.id,
                    m.path.display(),
                    origin.trim()
                ),
            )
            .with_hint(format!(
                "remove and re-add the marketplace (`coda plugin marketplace remove {}`)",
                m.id
            )));
        }
        install::fetch_and_reset(&m.path, m.git_ref.as_deref()).map_err(PluginError::git)?;
        Ok(())
    }

    /// Updates the Coda-managed git clones among `markets` (others are left
    /// alone); returns the ids whose checkout moved. Failures become
    /// warnings: the current catalog is then used. With `report`, each
    /// marketplace that moved is noted in `warnings` too.
    fn refresh_marketplaces(
        &self,
        markets: &[&MarketplaceRef],
        report: bool,
        warnings: &mut Vec<String>,
    ) -> BTreeSet<String> {
        let mut moved = BTreeSet::new();
        for m in markets {
            let MarketplaceKind::Git { url } = &m.kind else {
                continue;
            };
            if !self.is_managed_checkout(m) {
                continue;
            }
            let before = install::head_commit(&m.path).ok();
            match self.update_git_marketplace(m, url) {
                Ok(()) => {
                    if install::head_commit(&m.path).ok() != before {
                        if report {
                            warnings.push(format!("updated marketplace '{}'", m.id));
                        }
                        moved.insert(m.id.clone());
                    }
                }
                Err(e) => warnings.push(format!(
                    "marketplace '{}' was not refreshed; using its current catalog: {e}",
                    m.id
                )),
            }
        }
        moved
    }

    // ── plugins ──────────────────────────────────────────────────────────────

    /// Installs from a local directory (referenced in place), a git URL
    /// (`url[#ref]`, cloned into `<coda_dir>/plugins/<name>`) or
    /// `name@marketplace` (enabled). Never records approvals.
    pub fn install(&self, source: &str) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let source = source.trim();
        let mut notes = Vec::new();
        let name = if let Some((plugin, market)) = parse_marketplace_ref(source) {
            let (name, n) = self.install_from_marketplace(plugin, market)?;
            notes = n;
            name
        } else if install::looks_like_git_url(source) {
            self.install_from_git(source)?
        } else if Path::new(source).is_dir() {
            self.install_from_path(Path::new(source))?
        } else {
            return Err(PluginError::new(
                PluginErrorKind::InvalidParams,
                format!("'{source}' is not a directory, a git URL (url[#ref]) or name@marketplace"),
            ));
        };
        let set = self.discover()?;
        let status = self.status_of(&set, &name);
        let approval = approval_of(&status);
        let mut warnings = notes;
        warnings.extend(status.errors.iter().cloned());
        Ok(PluginOpResult {
            operation: "install".into(),
            status: if approval.pending.is_empty() {
                "installed"
            } else {
                "approvalRequired"
            }
            .into(),
            warnings,
            reload: self.reload_for(true, &[&status]),
            plugin: Some(status),
            approval: Some(approval),
            migrated,
            ..Default::default()
        })
    }

    /// Installs `plugin` from `market`; returns the plugin name and notes
    /// for the result.
    fn install_from_marketplace(
        &self,
        plugin: &str,
        market: &str,
    ) -> Result<(String, Vec<String>), PluginError> {
        let settings = self.read_settings()?;
        let (parsed, _) = PluginSettings::from_settings(&settings, &self.coda_dir);
        let m = find_marketplace(&parsed, market)?;
        if let MarketplaceKind::Git { url } = &m.kind {
            self.ensure_cloned(m, url)?;
        }
        let catalog = catalog::read(&m.path, m.locality())
            .map_err(|e| PluginError::new(PluginErrorKind::InvalidCatalog, e))?;
        let entry = catalog.as_ref().and_then(|c| c.entry(plugin));
        if let Some(entry) = entry {
            match &entry.source {
                EntrySource::Git { .. } => return self.install_remote_entry(m, entry, &settings),
                EntrySource::Unsupported { reason, .. } | EntrySource::Invalid { reason, .. } => {
                    return Err(PluginError::new(
                        PluginErrorKind::UnsupportedSource,
                        format!(
                            "marketplace '{market}' lists '{plugin}', but Coda cannot install it: {reason}"
                        ),
                    ))
                }
                EntrySource::Relative(_) => {}
            }
        }
        let set = self.discover_with(&settings);
        let source = PluginSource::Marketplace(market.to_owned());
        let offered: Vec<&PluginDescriptor> =
            set.plugins.iter().filter(|p| p.source == source).collect();
        let entry_root = entry
            .and_then(|e| e.relative_root(&m.path))
            .and_then(Result::ok)
            .map(|r| canonical(&r));
        let found = entry_root
            .as_ref()
            .and_then(|root| offered.iter().find(|p| &p.root == root))
            .or_else(|| offered.iter().find(|p| p.name.eq_ignore_ascii_case(plugin)))
            .ok_or_else(|| {
                let names: Vec<&str> = offered.iter().map(|p| p.name.as_str()).collect();
                PluginError::new(
                    PluginErrorKind::UnknownPlugin,
                    format!("marketplace '{market}' offers no plugin '{plugin}'"),
                )
                .with_hint(if names.is_empty() {
                    format!("marketplace '{market}' offers no plugins")
                } else {
                    format!("offered: {}", names.join(", "))
                })
            })?;
        let name = found.name.clone();
        self.edit_plugins(|p| {
            object(p, "enabled").insert(name.clone(), Value::Bool(true));
        })?;
        Ok((name, Vec::new()))
    }

    /// Installs a git catalog entry into `<coda_dir>/plugins/<entry name>`:
    /// clones it (at the pinned commit when there is one) into a staging
    /// directory, keeps only the entry's `path` when it has one, writes the
    /// receipt there and then moves the plugin into place.
    ///
    /// The directory is named after the entry, but discovery (and so
    /// enablement) keys plugins by their manifest name, which is what gets
    /// enabled; a differing manifest name is reported in a note. Either name
    /// already taken (an existing directory, or a discovered plugin of that
    /// name) is a conflict.
    fn install_remote_entry(
        &self,
        m: &MarketplaceRef,
        entry: &CatalogEntry,
        settings: &Value,
    ) -> Result<(String, Vec<String>), PluginError> {
        if !manifest::is_safe_dir_name(&entry.name) {
            return Err(PluginError::new(
                PluginErrorKind::InvalidParams,
                format!(
                    "catalog entry name '{}' cannot be used as a directory name",
                    entry.name
                ),
            ));
        }
        let plugins_dir = self.coda_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir).map_err(|e| {
            PluginError::io(format!("cannot create {}: {e}", plugins_dir.display()))
        })?;
        let set = self.discover_with(settings);
        let taken = |name: &str| -> Result<(), PluginError> {
            let dir = plugins_dir.join(name);
            let at = if dir.exists() {
                Some(dir)
            } else {
                set.find(name).map(|p| p.root.clone())
            };
            match at {
                Some(at) => Err(PluginError::new(
                    PluginErrorKind::Conflict,
                    format!("plugin '{name}' is already installed at {}", at.display()),
                )
                .with_hint("update it with `coda plugin update` or remove it first")),
                None => Ok(()),
            }
        };
        taken(&entry.name)?;
        let dest = plugins_dir.join(&entry.name);
        let pin = GitPin::of_entry(&m.id, entry)?;
        let staging = install::staging_dir(&plugins_dir);
        let result = stage_git(&staging, &pin).and_then(|staged| {
            if !staged.name.eq_ignore_ascii_case(&entry.name) {
                taken(&staged.name)?;
            }
            std::fs::rename(&staged.root, &dest).map_err(|e| {
                PluginError::io(format!("cannot move the checkout into place: {e}"))
            })?;
            Ok(staged.name)
        });
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        let name = result?;
        self.edit_plugins(|p| {
            object(p, "enabled").insert(name.clone(), Value::Bool(true));
        })?;
        let mut notes = Vec::new();
        if name != entry.name {
            notes.push(format!(
                "catalog entry '{}' installed as plugin '{name}' (its manifest name) in {}",
                entry.name,
                dest.display()
            ));
        }
        Ok((name, notes))
    }

    /// Updates a git install. Installs pinned to a commit, limited to a
    /// subdirectory or made from a marketplace entry are re-resolved (a
    /// marketplace install follows the entry as the catalog lists it now),
    /// re-cloned and swapped in; plain clones are fetched and reset.
    ///
    /// Nothing is cloned when the target is the commit already installed
    /// (and the pin is otherwise the same): a pinned `sha` is compared
    /// directly, a tracked ref is resolved with `git ls-remote` first (if
    /// that fails the install is re-cloned anyway).
    fn update_receipt_install(
        &self,
        plugin: &PluginDescriptor,
        receipt: &Value,
    ) -> Result<UpdateOutcome, PluginError> {
        let text = |k: &str| {
            receipt
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let market = text("marketplace");
        if market.is_none() && text("subdir").is_none() && text("sha").is_none() {
            return update_git_plugin(plugin, receipt);
        }
        let pin = match market {
            Some(market) => {
                let entry_name = text("entry").unwrap_or_else(|| plugin.name.clone());
                let settings = self.read_settings()?;
                let (parsed, _) = PluginSettings::from_settings(&settings, &self.coda_dir);
                let m = find_marketplace(&parsed, &market)?;
                let catalog = catalog::read(&m.path, m.locality())
                    .map_err(|e| PluginError::new(PluginErrorKind::InvalidCatalog, e))?;
                let entry = catalog
                    .as_ref()
                    .and_then(|c| c.entry(&entry_name))
                    .ok_or_else(|| {
                        PluginError::new(
                            PluginErrorKind::UnknownPlugin,
                            format!("marketplace '{market}' no longer lists '{entry_name}'"),
                        )
                    })?;
                GitPin::of_entry(&market, entry)?
            }
            None => GitPin {
                url: text("url").unwrap_or_default(),
                git_ref: text("ref"),
                sha: text("sha"),
                subdir: text("subdir"),
                origin: None,
                entry_manifest: receipt
                    .get("catalogEntry")
                    .filter(|v| v.is_object())
                    .cloned(),
            },
        };
        if pin.is_installed(receipt) {
            return Ok(UpdateOutcome::Unchanged);
        }
        let parent = plugin
            .root
            .parent()
            .ok_or_else(|| PluginError::io("the plugin has no parent directory"))?;
        let staging = install::staging_dir(parent);
        let result =
            stage_git(&staging, &pin).and_then(|staged| swap_in(&staged.root, &plugin.root));
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result.map(|warnings| UpdateOutcome::Updated { warnings })
    }

    /// Clones `url[#ref]` into `<coda_dir>/plugins/<manifest name>`; a
    /// `#ref` that is a full commit hash is checked out as that commit.
    fn install_from_git(&self, source: &str) -> Result<String, PluginError> {
        let (url, git_ref) = install::split_ref(source);
        if let Some(r) = &git_ref {
            install::check_ref(r)
                .map_err(|e| PluginError::new(PluginErrorKind::InvalidParams, e))?;
        }
        let plugins_dir = self.coda_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir).map_err(|e| {
            PluginError::io(format!("cannot create {}: {e}", plugins_dir.display()))
        })?;
        let staging = install::staging_dir(&plugins_dir);
        let result = (|| {
            install::clone_ref(&url, git_ref.as_deref(), &staging).map_err(PluginError::git)?;
            let (manifest, _) = manifest::load(&staging)
                .ok_or_else(|| {
                    PluginError::new(
                        PluginErrorKind::InvalidParams,
                        "the repository root is not a plugin (no plugin.json)",
                    )
                    .with_hint("for a marketplace use `coda plugin marketplace add`")
                })?
                .map_err(|e| PluginError::new(PluginErrorKind::InvalidParams, e))?;
            let dest = plugins_dir.join(&manifest.name);
            if !manifest::is_safe_dir_name(&manifest.name) {
                return Err(PluginError::new(
                    PluginErrorKind::InvalidParams,
                    format!(
                        "plugin name '{}' cannot be used as a directory name",
                        manifest.name
                    ),
                ));
            }
            if dest.exists() {
                return Err(PluginError::new(
                    PluginErrorKind::Conflict,
                    format!(
                        "plugin '{}' is already installed at {}",
                        manifest.name,
                        dest.display()
                    ),
                )
                .with_hint("update it with `coda plugin update` or remove it first"));
            }
            // The receipt is written before the move, so a failure never
            // leaves a receipt-less directory behind.
            let commit = install::head_commit(&staging).map_err(PluginError::git)?;
            install::write_receipt(&staging, &url, git_ref.as_deref(), &commit)
                .map_err(PluginError::io)?;
            std::fs::rename(&staging, &dest).map_err(|e| {
                PluginError::io(format!("cannot move the checkout into place: {e}"))
            })?;
            Ok(manifest.name)
        })();
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        let name = result?;
        self.edit_plugins(|p| {
            if let Some(Value::Bool(false)) = p.get("enabled").and_then(|e| e.get(&name)) {
                object(p, "enabled").insert(name.clone(), Value::Bool(true));
            }
        })?;
        Ok(name)
    }

    fn install_from_path(&self, path: &Path) -> Result<String, PluginError> {
        let root = canonical(path);
        let (manifest, _) = manifest::load(&root)
            .ok_or_else(|| {
                PluginError::new(
                    PluginErrorKind::InvalidParams,
                    format!("no plugin.json in {}", root.display()),
                )
            })?
            .map_err(|e| PluginError::new(PluginErrorKind::InvalidParams, e))?;
        let entry = root.to_string_lossy().into_owned();
        let name = manifest.name;
        self.edit_plugins(|p| {
            let paths = array(p, "paths");
            if !paths
                .iter()
                .any(|v| v.as_str().is_some_and(|s| is_path_entry(s, &root)))
            {
                paths.push(Value::String(entry));
            }
            if let Some(Value::Bool(false)) = p.get("enabled").and_then(|e| e.get(&name)) {
                object(p, "enabled").insert(name.clone(), Value::Bool(true));
            }
        })?;
        Ok(name)
    }

    /// Sets `plugins.enabled.<name>`.
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let set = self.discover()?;
        let plugin = find(&set, name)?;
        let was = plugin.enabled;
        let name = plugin.name.clone();
        self.edit_plugins(|p| {
            object(p, "enabled").insert(name.clone(), Value::Bool(enabled));
        })?;
        let set = self.discover()?;
        let status = self.status_of(&set, &name);
        Ok(PluginOpResult {
            operation: if enabled { "enable" } else { "disable" }.into(),
            status: if enabled { "enabled" } else { "disabled" }.into(),
            approval: enabled.then(|| approval_of(&status)),
            reload: self.reload_for(was != enabled, &[&status]),
            plugin: Some(status),
            migrated,
            ..Default::default()
        })
    }

    /// Updates git installs made by this service (all when `name` is `None`)
    /// and re-evaluates their approvals. Updating all continues past a
    /// failing plugin and reports it in `warnings`; `plugins` lists what was
    /// updated.
    ///
    /// Catalogs are refreshed first, so updates follow the current catalog:
    /// updating one plugin installed from a marketplace entry first updates
    /// that marketplace, and updating all first updates every git
    /// marketplace (in both cases only clones Coda manages). With `None`, the
    /// enabled plugins of a marketplace that moved count as updated too.
    pub fn update(&self, name: Option<&str>) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let set = self.discover()?;
        let named_market = match name {
            Some(n) => {
                let plugin = find(&set, n)?;
                self.installed_here(plugin)
                    .then(|| install::read_receipt(&plugin.root))
                    .flatten()
                    .and_then(|r| r.get("marketplace").and_then(Value::as_str).map(str::to_owned))
            }
            None => None,
        };
        let mut warnings = Vec::new();
        let settings = self.read_settings()?;
        let (parsed, _) = PluginSettings::from_settings(&settings, &self.coda_dir);
        let markets: Vec<&MarketplaceRef> = parsed
            .marketplaces
            .iter()
            .filter(|m| match name {
                Some(_) => named_market.as_deref() == Some(m.id.as_str()),
                None => true,
            })
            .collect();
        let moved = self.refresh_marketplaces(&markets, name.is_none(), &mut warnings);
        let set = if moved.is_empty() {
            set
        } else {
            self.discover()?
        };
        let mut updated = Vec::new();
        for plugin in set
            .plugins
            .iter()
            .filter(|p| name.is_none_or(|n| n.eq_ignore_ascii_case(&p.name)))
        {
            // Only git installs this service made: a receipt in a project or
            // referenced directory is just a file someone shipped.
            let receipt = if self.installed_here(plugin) {
                install::read_receipt(&plugin.root)
            } else {
                None
            };
            if let Some(receipt) = receipt {
                match self.update_receipt_install(plugin, &receipt) {
                    Ok(UpdateOutcome::Updated { warnings: w }) => {
                        updated.push(plugin.name.clone());
                        warnings.extend(w);
                    }
                    Ok(UpdateOutcome::Unchanged) => {}
                    Err(e) if name.is_none() => {
                        warnings.push(format!("'{}' was not updated: {e}", plugin.name))
                    }
                    Err(e) => return Err(e),
                }
            } else if name.is_some() {
                warnings.push(format!(
                    "'{}' is loaded in place from {}; nothing to update",
                    plugin.name,
                    plugin.root.display()
                ));
            } else if plugin.enabled
                && matches!(&plugin.source, PluginSource::Marketplace(m) if moved.contains(m))
            {
                updated.push(plugin.name.clone());
            }
        }
        let set = self.discover()?;
        let trust = PluginTrustStore::load(&self.coda_dir);
        let plugins: Vec<PluginStatus> = self
            .statuses(&set, &trust)
            .into_iter()
            .filter(|s| {
                updated.contains(&s.name) || name.is_some_and(|n| n.eq_ignore_ascii_case(&s.name))
            })
            .collect();
        let approval = aggregate_approval(&plugins);
        let status = if updated.is_empty() {
            "unchanged"
        } else if approval.pending.is_empty() {
            "updated"
        } else {
            "approvalRequired"
        };
        let affected: Vec<&PluginStatus> = plugins
            .iter()
            .filter(|p| updated.contains(&p.name))
            .collect();
        let reload = self.reload_for(!updated.is_empty(), &affected);
        Ok(PluginOpResult {
            operation: "update".into(),
            status: status.into(),
            plugin: name.and_then(|_| plugins.first().cloned()),
            plugins,
            approval: Some(approval),
            warnings,
            migrated,
            reload,
            ..Default::default()
        })
    }

    /// Removes a plugin: deletes a git install this service made (one with
    /// a Coda git receipt under `<coda_dir>/plugins`), drops a path
    /// reference (or disables a plugin found through a referenced
    /// directory), or disables a marketplace plugin. Project plugins and
    /// user plugins without a Coda git receipt are never deleted: the error
    /// tells the user which directory to delete.
    ///
    /// The result reports the plugin as it is afterwards.
    pub fn remove(&self, name: &str) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let set = self.discover()?;
        let plugin = find(&set, name)?.clone();
        let before = self.status_of(&set, &plugin.name);
        let status = match &plugin.source {
            PluginSource::User if self.installed_here(&plugin) => {
                std::fs::remove_dir_all(&plugin.root).map_err(|e| {
                    PluginError::io(format!("cannot delete {}: {e}", plugin.root.display()))
                })?;
                self.edit_plugins(|p| {
                    object(p, "enabled").remove(&plugin.name);
                })?;
                "removed"
            }
            PluginSource::Path => {
                let root = plugin.root.clone();
                let mut dropped = false;
                self.edit_plugins(|p| {
                    let paths = array(p, "paths");
                    let count = paths.len();
                    paths.retain(|v| !v.as_str().is_some_and(|s| is_path_entry(s, &root)));
                    dropped = paths.len() != count;
                    if !dropped {
                        // Referenced through a containing directory: disable instead.
                        object(p, "enabled").insert(plugin.name.clone(), Value::Bool(false));
                    }
                })?;
                if dropped {
                    "removed"
                } else {
                    "disabled"
                }
            }
            PluginSource::Marketplace(_) => {
                self.edit_plugins(|p| {
                    object(p, "enabled").insert(plugin.name.clone(), Value::Bool(false));
                })?;
                "disabled"
            }
            PluginSource::Project | PluginSource::User => {
                return Err(PluginError::new(
                    PluginErrorKind::Unsupported,
                    format!(
                        "'{}' lives at {} and was not installed by Coda; delete that directory to remove it",
                        plugin.name,
                        plugin.root.display()
                    ),
                ));
            }
        };
        let after = self.discover()?;
        let plugin_status = if after.find(&plugin.name).is_some() {
            self.status_of(&after, &plugin.name)
        } else {
            let mut gone = before;
            gone.enabled = false;
            gone.requires_new_engine = match &self.loaded {
                Some(snapshot) => snapshot.was_active(&plugin.name),
                None => plugin.is_active(),
            };
            gone
        };
        Ok(PluginOpResult {
            operation: "remove".into(),
            status: status.into(),
            reload: self.reload_for(true, &[&plugin_status]),
            plugin: Some(plugin_status),
            migrated,
            ..Default::default()
        })
    }

    /// Approves exactly the pending components whose keys are given. Every
    /// key must belong to a component that is pending *now*; otherwise
    /// nothing is recorded and the client must re-read the pending list.
    pub fn approve(&self, name: &str, keys: &[String]) -> Result<PluginOpResult, PluginError> {
        let (_lock, migrated) = self.begin_change()?;
        let set = self.discover()?;
        let plugin = find(&set, name)?;
        let mut trust = PluginTrustStore::load(&self.coda_dir);
        let pending: Vec<(String, trust::ExecComponent)> = trust
            .pending(plugin)
            .into_iter()
            .map(|c| (trust::approval_key(plugin, c), c.clone()))
            .collect();
        let changed = || {
            PluginError::new(
                PluginErrorKind::ApprovalChanged,
                format!(
                    "the approval keys do not match the components of '{}' pending now",
                    plugin.name
                ),
            )
            .with_hint(
                "re-read the pending components (with their keys) and approve what you were shown",
            )
        };
        if keys.is_empty()
            || keys
                .iter()
                .any(|k| !pending.iter().any(|(key, _)| key == k))
        {
            return Err(changed());
        }
        let mut approved = Vec::new();
        for (key, component) in &pending {
            if keys.contains(key) {
                trust.approve(plugin, component);
                approved.push(component.label());
            }
        }
        trust
            .save()
            .map_err(|e| PluginError::io(format!("cannot save plugin approvals: {e}")))?;
        let status = self.status_of(&set, &plugin.name);
        let state = if status.pending_approval.is_empty() {
            "approved"
        } else {
            "partial"
        };
        Ok(PluginOpResult {
            operation: "approve".into(),
            status: state.into(),
            approval: Some(ApprovalOutcome {
                state: state.into(),
                pending: status.pending_approval.clone(),
                approved,
            }),
            reload: self.reload_for(true, &[&status]),
            plugin: Some(status),
            migrated,
            ..Default::default()
        })
    }

    /// Declines the pending components. Nothing is recorded: they stay
    /// pending and never run.
    pub fn deny(&self, name: &str) -> Result<PluginOpResult, PluginError> {
        self.check_policy()?;
        let set = self.discover()?;
        find(&set, name)?;
        let status = self.status_of(&set, name);
        let (outcome, state) = if status.pending_approval.is_empty() {
            ("nothingPending", status.trust.clone())
        } else {
            ("denied", "denied".to_owned())
        };
        Ok(PluginOpResult {
            operation: "deny".into(),
            status: outcome.into(),
            approval: Some(ApprovalOutcome {
                state,
                pending: status.pending_approval.clone(),
                approved: Vec::new(),
            }),
            plugin: Some(status),
            reload: reload_advice(false),
            ..Default::default()
        })
    }

    /// The reload advice for a change affecting `plugins`. With a snapshot
    /// of the running engine, a new engine is needed exactly when an
    /// affected plugin differs from what it loaded (even if this call
    /// changed nothing on disk); without one, every change asks.
    fn reload_for(&self, changed: bool, plugins: &[&PluginStatus]) -> ReloadAdvice {
        reload_advice(match &self.loaded {
            Some(_) => plugins.iter().any(|p| p.requires_new_engine),
            None => changed,
        })
    }

    /// The reload advice for a change to the marketplaces `ids`, given the
    /// plugins discovered `before` it. With a snapshot, a new engine is
    /// needed when an enabled plugin they offer now differs from what was
    /// loaded, or when one the engine had active is gone.
    fn marketplace_reload(
        &self,
        changed: bool,
        before: &PluginSet,
        ids: &BTreeSet<String>,
    ) -> ReloadAdvice {
        let Some(snapshot) = &self.loaded else {
            return reload_advice(changed);
        };
        let Ok(after) = self.discover() else {
            return reload_advice(changed);
        };
        let trust = PluginTrustStore::load(&self.coda_dir);
        let offered = |set: &PluginSet| -> Vec<String> {
            set.plugins
                .iter()
                .filter(|p| matches!(&p.source, PluginSource::Marketplace(m) if ids.contains(m)))
                .map(|p| p.name.clone())
                .collect()
        };
        let names: BTreeSet<String> = offered(before).into_iter().chain(offered(&after)).collect();
        let required = names.iter().any(|name| match after.find(name) {
            Some(p) => p.enabled && snapshot.compare(p, trust.state(p).as_str()).2,
            None => snapshot.was_active(name),
        });
        reload_advice(required)
    }

    // ── internals ────────────────────────────────────────────────────────────

    fn check_policy(&self) -> Result<(), PluginError> {
        let policy = self.policy();
        if policy.enabled {
            return Ok(());
        }
        Err(PluginError::new(
            PluginErrorKind::NotAuthorized,
            policy
                .reason
                .unwrap_or_else(|| "plugin management is disabled on this host".into()),
        )
        .with_hint("ask the host's owner; plugin changes are refused here"))
    }

    /// The preamble of every change: the process-wide mutation lock, then
    /// authorization, then legacy migration. Returns the lock guard (hold it
    /// for the whole operation) and the migration notes.
    fn begin_change(&self) -> Result<(MutexGuard<'static, ()>, Vec<String>), PluginError> {
        let lock = mutation_lock();
        self.check_policy()?;
        sweep_stale(
            &[
                self.coda_dir.join("plugins"),
                self.coda_dir.join("marketplaces"),
            ],
            STALE_AFTER,
            std::time::SystemTime::now(),
        );
        let settings = self.read_settings()?;
        let migration = migrate::migrate(&settings, self.read_plugin_state().as_ref());
        if migration.settings != settings {
            self.save_settings(&settings, &migration.settings)?;
        }
        if let Some(state) = &migration.plugin_state {
            let path = self.plugin_state_path();
            super::write_json_atomic(&path, state)
                .map_err(|e| PluginError::io(format!("cannot write {}: {e}", path.display())))?;
        }
        Ok((lock, migration.notes))
    }

    fn plugin_state_path(&self) -> PathBuf {
        self.coda_dir.join("plugin-state.json")
    }

    fn read_plugin_state(&self) -> Option<Value> {
        let text = std::fs::read_to_string(self.plugin_state_path()).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    fn read_settings(&self) -> Result<Value, PluginError> {
        coda_boot::settings_store::read_document(&self.settings_path)
            .map(|d| d.unwrap_or_else(|| Value::Object(Map::new())))
            .map_err(|e| PluginError::io(e.safe_summary()))
    }

    fn save_settings(&self, original: &Value, edited: &Value) -> Result<(), PluginError> {
        if let Some(dir) = self.settings_path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| PluginError::io(format!("cannot create {}: {e}", dir.display())))?;
        }
        coda_boot::settings_store::save_changes(&self.settings_path, original, edited)
            .map_err(|e| PluginError::io(e.safe_summary()))
    }

    /// Applies `edit` to the settings root as a locked delta.
    fn edit_settings(
        &self,
        edit: impl FnOnce(&mut Map<String, Value>) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        let original = self.read_settings()?;
        let mut edited = original.clone();
        let root = edited
            .as_object_mut()
            .ok_or_else(|| PluginError::io("settings.json is not an object"))?;
        edit(root)?;
        if edited != original {
            self.save_settings(&original, &edited)?;
        }
        Ok(())
    }

    /// Applies `edit` to the `plugins` object of the settings.
    fn edit_plugins(&self, edit: impl FnOnce(&mut Map<String, Value>)) -> Result<(), PluginError> {
        self.edit_settings(|root| {
            edit(plugins_object(root)?);
            Ok(())
        })
    }

    fn discover_with(&self, settings: &Value) -> PluginSet {
        discover_from_settings(&self.workspace, &self.coda_dir, settings)
    }

    fn discover(&self) -> Result<PluginSet, PluginError> {
        Ok(self.discover_with(&self.read_settings()?))
    }

    /// A git install made by this service: a user plugin under
    /// `<coda_dir>/plugins` carrying the git receipt Coda writes. Only these
    /// are ever updated or deleted.
    fn installed_here(&self, plugin: &PluginDescriptor) -> bool {
        let user_dir = canonical(&self.coda_dir.join("plugins"));
        plugin.source == PluginSource::User
            && plugin.root.starts_with(&user_dir)
            && install::read_receipt(&plugin.root)
                .is_some_and(|r| r.get("source").and_then(Value::as_str) == Some("git"))
    }

    /// Every marketplace id the settings mention, in either shape.
    fn registered_ids(&self, settings: &Value) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        for map in [
            settings.get("plugins").and_then(|p| p.get("marketplaces")),
            settings.get("marketplaces"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        {
            ids.extend(map.keys().cloned());
        }
        ids
    }

    fn statuses(&self, set: &PluginSet, trust: &PluginTrustStore) -> Vec<PluginStatus> {
        let mut components = super::wiring::components_by_plugin(&self.workspace, set);
        set.plugins
            .iter()
            .map(|p| {
                let c = components.remove(&p.name).unwrap_or_default();
                self.plugin_status(p, trust, c)
            })
            .collect()
    }

    /// The status of `name`, which must exist in `set`.
    fn status_of(&self, set: &PluginSet, name: &str) -> PluginStatus {
        let trust = PluginTrustStore::load(&self.coda_dir);
        let mut components = super::wiring::components_by_plugin(&self.workspace, set);
        let p = set.find(name).expect("caller checked the plugin exists");
        let c = components.remove(&p.name).unwrap_or_default();
        self.plugin_status(p, &trust, c)
    }

    fn plugin_status(
        &self,
        p: &PluginDescriptor,
        trust: &PluginTrustStore,
        components: WirePluginComponents,
    ) -> PluginStatus {
        let pending_approval: Vec<PendingComponent> = trust
            .pending(p)
            .into_iter()
            .map(|c| PendingComponent {
                label: c.label(),
                kind: c.kind.to_owned(),
                name: c.name.clone(),
                key: trust::approval_key(p, c),
                definition: c.definition.clone(),
            })
            .collect();
        let bytes = p
            .manifest_bytes
            .strip_prefix(b"\xef\xbb\xbf".as_slice())
            .unwrap_or(&p.manifest_bytes);
        let mut unsupported = serde_json::from_slice::<Value>(bytes)
            .map(|v| manifest::unsupported_keys(&v))
            .unwrap_or_default();
        unsupported.extend(p.unsupported.iter().cloned());
        let trust_state = trust.state(p).as_str().to_owned();
        let (loaded, loaded_version, requires_new_engine) = match &self.loaded {
            None => (false, None, p.is_active()),
            Some(snapshot) => snapshot.compare(p, &trust_state),
        };
        PluginStatus {
            name: p.name.clone(),
            version: p.version.clone(),
            description: p.description.clone(),
            source: p.source.label(),
            root: p.root.to_string_lossy().into_owned(),
            enabled: p.enabled,
            trust: trust_state,
            pending_approval,
            components,
            unsupported,
            errors: p.errors.clone(),
            notes: p.notes.clone(),
            origin: Some(self.origin(p)),
            loaded,
            loaded_version,
            requires_new_engine,
        }
    }

    fn origin(&self, p: &PluginDescriptor) -> PluginOrigin {
        let receipt = if self.installed_here(p) {
            install::read_receipt(&p.root)
        } else {
            None
        };
        if let Some(r) = receipt {
            let text = |k: &str| r.get(k).and_then(Value::as_str).map(str::to_owned);
            return PluginOrigin {
                kind: text("source").unwrap_or_else(|| "git".into()),
                url: text("url"),
                git_ref: text("ref"),
                commit: text("commit"),
                subdir: text("path").or_else(|| text("subdir")),
                marketplace: text("marketplace"),
                installed_at: text("installedAt"),
                content_hash: text("contentHash"),
            };
        }
        let (kind, marketplace) = match &p.source {
            PluginSource::User => ("user", None),
            PluginSource::Project => ("project", None),
            PluginSource::Path => ("path", None),
            PluginSource::Marketplace(id) => ("marketplace", Some(id.clone())),
        };
        PluginOrigin {
            kind: kind.into(),
            marketplace,
            ..Default::default()
        }
    }

    /// `(marketplace id, lowercase entry name)` of every git install this
    /// service made from a marketplace entry.
    fn remote_installs(&self, set: &PluginSet) -> BTreeSet<(String, String)> {
        set.plugins
            .iter()
            .filter(|p| self.installed_here(p))
            .filter_map(|p| {
                let r = install::read_receipt(&p.root)?;
                let market = r.get("marketplace")?.as_str()?.to_owned();
                let entry = r.get("entry")?.as_str()?.to_ascii_lowercase();
                Some((market, entry))
            })
            .collect()
    }

    fn marketplace_statuses(&self, settings: &Value, set: &PluginSet) -> Vec<MarketplaceStatus> {
        let (parsed, _) = PluginSettings::from_settings(settings, &self.coda_dir);
        let remote = self.remote_installs(set);
        let mut out: Vec<MarketplaceStatus> = parsed
            .marketplaces
            .iter()
            .map(|m| marketplace_status(m, set, &remote))
            .collect();
        // Legacy entries discovery cannot use are still listed, with why.
        if let Some(map) = settings.get("marketplaces").and_then(Value::as_object) {
            for (id, value) in map {
                if out.iter().any(|m| m.id == *id) {
                    continue;
                }
                let src = value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string());
                out.push(MarketplaceStatus {
                    id: id.clone(),
                    kind: "legacy".into(),
                    path: src.clone(),
                    errors: vec![format!(
                        "legacy marketplace '{id}' ({src}) uses an unsupported source; it is not loaded"
                    )],
                    legacy: true,
                    ..Default::default()
                });
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }
}

fn find<'a>(set: &'a PluginSet, name: &str) -> Result<&'a PluginDescriptor, PluginError> {
    set.find(name).ok_or_else(|| {
        let names: Vec<&str> = set.plugins.iter().map(|p| p.name.as_str()).collect();
        PluginError::new(
            PluginErrorKind::UnknownPlugin,
            format!("no plugin named '{name}'"),
        )
        .with_hint(if names.is_empty() {
            "no plugins are installed".to_owned()
        } else {
            format!("installed: {}", names.join(", "))
        })
    })
}

fn find_marketplace<'a>(
    parsed: &'a PluginSettings,
    id: &str,
) -> Result<&'a MarketplaceRef, PluginError> {
    parsed
        .marketplaces
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| {
            unknown_marketplace(
                id,
                &parsed.marketplaces.iter().map(|m| m.id.clone()).collect(),
            )
        })
}

fn unknown_marketplace(id: &str, registered: &BTreeSet<String>) -> PluginError {
    PluginError::new(
        PluginErrorKind::UnknownMarketplace,
        format!("no marketplace '{id}'"),
    )
    .with_hint(if registered.is_empty() {
        "no marketplaces are registered; add one with `coda plugin marketplace add`".to_owned()
    } else {
        format!(
            "registered marketplaces: {}",
            registered.iter().cloned().collect::<Vec<_>>().join(", ")
        )
    })
}

fn check_new_id(id: &str, registered: &BTreeSet<String>) -> Result<(), PluginError> {
    if !manifest::is_safe_dir_name(id) {
        return Err(PluginError::new(
            PluginErrorKind::InvalidParams,
            format!(
                "marketplace id '{id}' is not valid: use letters, digits, '-', '_' or '.', \
                 not ending in '.' and not a reserved device name (CON, NUL, COM1, …)"
            ),
        ));
    }
    if registered.contains(id) {
        return Err(PluginError::new(
            PluginErrorKind::Conflict,
            format!("marketplace '{id}' is already registered"),
        )
        .with_hint(format!(
            "remove it first (`coda plugin marketplace remove {id}`) or choose another id"
        )));
    }
    Ok(())
}

/// The requested id, else a safe catalog name, else the fallback.
fn pick_id(requested: Option<String>, catalog_name: Option<String>, fallback: String) -> String {
    requested
        .or_else(|| catalog_name.filter(|n| manifest::is_safe_dir_name(n)))
        .unwrap_or(fallback)
}

/// Where a new marketplace comes from.
enum AddSource {
    /// An existing directory (canonical), read in place.
    Directory(PathBuf),
    /// Something to clone; `hash_ref` is a `#ref` suffix of the source.
    Git {
        url: String,
        hash_ref: Option<String>,
    },
}

/// Absolute, `.`/`..`/`~`-prefixed or containing `\`: a local path, never a
/// GitHub shorthand.
fn is_path_like(source: &str) -> bool {
    Path::new(source).is_absolute()
        || source.starts_with('/')
        || source.starts_with('.')
        || source.starts_with('~')
        || source.contains('\\')
}

fn existing_dir(source: &str) -> Result<PathBuf, PluginError> {
    let path = expand_home(source);
    if path.is_dir() {
        Ok(canonical(&path))
    } else {
        Err(PluginError::new(
            PluginErrorKind::InvalidParams,
            format!("not a directory: {source}"),
        ))
    }
}

/// Decides how `source` is read; see [`PluginService::marketplace_add`].
fn resolve_marketplace_source(
    source: &str,
    kind: Option<MarketplaceSourceKind>,
) -> Result<AddSource, PluginError> {
    let git = |url: String, hash_ref: Option<String>| Ok(AddSource::Git { url, hash_ref });
    let (base, hash_ref) = install::split_ref(source);
    match kind {
        Some(MarketplaceSourceKind::Directory) => existing_dir(source).map(AddSource::Directory),
        Some(MarketplaceSourceKind::Git) => {
            if install::looks_like_git_url(&base) && !is_path_like(&base) {
                git(base, hash_ref)
            } else if is_path_like(&base) {
                let dir = existing_dir(&base)?;
                git(dir.to_string_lossy().into_owned(), hash_ref)
            } else if install::is_github_shorthand(&base) {
                git(install::github_url(&base), hash_ref)
            } else if expand_home(&base).is_dir() {
                let dir = existing_dir(&base)?;
                git(dir.to_string_lossy().into_owned(), hash_ref)
            } else {
                Err(PluginError::new(
                    PluginErrorKind::InvalidParams,
                    format!(
                        "'{source}' is not a git URL, a GitHub owner/repo or a local repository"
                    ),
                ))
            }
        }
        None => {
            if is_path_like(source) {
                existing_dir(source).map(AddSource::Directory)
            } else if install::looks_like_git_url(&base) {
                git(base, hash_ref)
            } else if install::is_github_shorthand(&base) {
                git(install::github_url(&base), hash_ref)
            } else if expand_home(source).is_dir() {
                existing_dir(source).map(AddSource::Directory)
            } else {
                Err(PluginError::new(
                    PluginErrorKind::InvalidParams,
                    format!("'{source}' is not a directory, a git URL or a GitHub owner/repo"),
                ))
            }
        }
    }
}

/// Whether the `plugins.paths` entry `entry` names `root` (canonical).
fn is_path_entry(entry: &str, root: &Path) -> bool {
    canonical(&expand_home(entry)) == root
}

/// Whether two git remote URLs name the same repository: equal strings, or
/// two spellings of one local path (`file://`, either slash, and on Windows
/// any case).
fn same_origin(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a == b {
        return true;
    }
    match (local_repo_path(a), local_repo_path(b)) {
        (Some(x), Some(y)) if cfg!(windows) => {
            x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase()
        }
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// The canonical directory a local remote URL names; `None` for remote URLs
/// and paths that do not exist.
fn local_repo_path(url: &str) -> Option<PathBuf> {
    let s = url
        .strip_prefix("file://")
        .unwrap_or(url)
        .replace('\\', "/");
    if s.contains("://") {
        return None;
    }
    // `file:///C:/repo` leaves `/C:/repo`.
    let s = match s.strip_prefix('/') {
        Some(rest) if cfg!(windows) && rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
        _ => s,
    };
    let path = Path::new(&s);
    path.exists().then(|| canonical(path))
}

/// The `plugins` object of the settings root, created when missing.
fn plugins_object(root: &mut Map<String, Value>) -> Result<&mut Map<String, Value>, PluginError> {
    root.entry("plugins")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| PluginError::io("settings `plugins` is not an object"))
}

/// Canonical when the path exists; otherwise its canonical parent joined
/// with its name, so not-yet-cloned paths compare like existing ones.
fn lenient_canonical(path: &Path) -> PathBuf {
    if path.exists() {
        return canonical(path);
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            lenient_canonical(parent).join(name)
        }
        _ => path.to_path_buf(),
    }
}

fn user_checkout(m: &MarketplaceRef) -> PluginError {
    PluginError::new(
        PluginErrorKind::Unsupported,
        format!(
            "marketplace '{}' at {} is a checkout you manage; update it yourself",
            m.id,
            m.path.display()
        ),
    )
    .with_hint("Coda only clones and resets marketplaces under its own marketplaces directory")
}

/// What updating one install did.
enum UpdateOutcome {
    /// A new checkout is in place; `warnings` are non-fatal leftovers.
    Updated { warnings: Vec<String> },
    /// The install is already at the target commit; nothing was cloned.
    Unchanged,
}

/// Fetches a git install to its receipt's ref and rewrites the receipt;
/// unchanged when the remote ref still names the installed commit.
fn update_git_plugin(
    plugin: &PluginDescriptor,
    receipt: &Value,
) -> Result<UpdateOutcome, PluginError> {
    let url = receipt["url"].as_str().unwrap_or_default().to_owned();
    let git_ref = receipt["ref"].as_str().map(str::to_owned);
    if let Some(r) = &git_ref {
        install::check_ref(r).map_err(PluginError::git)?;
    }
    let installed = receipt["commit"].as_str().map(str::to_ascii_lowercase);
    if installed.is_some() {
        if let Ok(Some(target)) = install::remote_commit(&url, git_ref.as_deref()) {
            if Some(target) == installed {
                return Ok(UpdateOutcome::Unchanged);
            }
        }
    }
    let commit =
        install::fetch_and_reset(&plugin.root, git_ref.as_deref()).map_err(PluginError::git)?;
    install::write_receipt(&plugin.root, &url, git_ref.as_deref(), &commit)
        .map_err(PluginError::io)?;
    Ok(UpdateOutcome::Updated {
        warnings: Vec::new(),
    })
}

/// What to check out for a git install, and where it came from.
struct GitPin {
    url: String,
    git_ref: Option<String>,
    /// A full commit; wins over `git_ref`.
    sha: Option<String>,
    /// The plugin's directory inside the repository.
    subdir: Option<String>,
    /// `(marketplace id, entry name)` for catalog installs.
    origin: Option<(String, String)>,
    /// The manifest to use (and record) when the plugin has no plugin.json.
    entry_manifest: Option<Value>,
}

impl GitPin {
    /// `true` when `receipt` records exactly this pin, checked out at the
    /// commit the pin names now: a pinned `sha` directly, otherwise the ref
    /// (or default branch) as `git ls-remote` reports it. `false` whenever
    /// that cannot be established.
    fn is_installed(&self, receipt: &Value) -> bool {
        let text = |k: &str| {
            receipt
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let Some(commit) = text("commit") else {
            return false;
        };
        let same_pin = text("url") == Some(self.url.as_str())
            && text("ref") == self.git_ref.as_deref()
            && text("sha") == self.sha.as_deref()
            && text("subdir") == self.subdir.as_deref();
        let same_entry = match (receipt.get("catalogEntry"), &self.entry_manifest) {
            (Some(stored), Some(current)) if stored.is_object() => {
                catalog::canonical_json(stored) == catalog::canonical_json(current)
            }
            _ => true,
        };
        if !same_pin || !same_entry {
            return false;
        }
        let target = match &self.sha {
            Some(sha) => Some(sha.to_ascii_lowercase()),
            None => install::remote_commit(&self.url, self.git_ref.as_deref())
                .ok()
                .flatten(),
        };
        target.is_some_and(|t| t.eq_ignore_ascii_case(commit))
    }

    fn of_entry(market: &str, entry: &CatalogEntry) -> Result<Self, PluginError> {
        match &entry.source {
            EntrySource::Git {
                url,
                git_ref,
                sha,
                subdir,
                ..
            } => Ok(Self {
                url: url.clone(),
                git_ref: git_ref.clone(),
                sha: sha.clone(),
                subdir: subdir.clone(),
                origin: Some((market.to_owned(), entry.name.clone())),
                entry_manifest: Some(entry.manifest_value()),
            }),
            other => Err(PluginError::new(
                PluginErrorKind::UnsupportedSource,
                format!(
                    "marketplace '{market}' lists '{}' as a {} source, not a git source",
                    entry.name,
                    other.kind_label()
                ),
            )),
        }
    }
}

/// A plugin directory prepared in a staging area, receipt included.
struct Staged {
    root: PathBuf,
    name: String,
}

/// Clones `pin` into `staging` and prepares the plugin directory there (the
/// checkout, or its `subdir`) with a receipt. Nothing outside `staging` is
/// touched.
fn stage_git(staging: &Path, pin: &GitPin) -> Result<Staged, PluginError> {
    let invalid = |m: String| PluginError::new(PluginErrorKind::InvalidParams, m);
    install::clone_at(
        &pin.url,
        pin.git_ref.as_deref(),
        pin.sha.as_deref(),
        staging,
    )
    .map_err(PluginError::git)?;
    let commit = install::head_commit(staging).map_err(PluginError::git)?;
    let root = match &pin.subdir {
        Some(sub) => {
            let root = manifest::resolve_contained(staging, sub).map_err(invalid)?;
            if !root.is_dir() {
                return Err(invalid(format!(
                    "'{sub}' is not a directory in {} at {commit}",
                    pin.url
                )));
            }
            root
        }
        None => staging.to_path_buf(),
    };
    let (name, catalog_entry) = match manifest::load(&root) {
        Some(Ok((m, _))) => (m.name, None),
        Some(Err(e)) => return Err(invalid(e)),
        None => match &pin.entry_manifest {
            Some(entry) => (manifest::parse(entry).map_err(invalid)?.name, Some(entry)),
            None => {
                return Err(invalid(format!(
                    "no plugin.json in {}{}",
                    pin.url,
                    pin.subdir
                        .as_deref()
                        .map(|s| format!(" at '{s}'"))
                        .unwrap_or_default()
                )))
            }
        },
    };
    let mut fields = json!({
        "url": pin.url,
        "ref": pin.git_ref,
        "sha": pin.sha,
        "subdir": pin.subdir,
        "commit": commit,
    });
    if let Some((market, entry)) = &pin.origin {
        fields["marketplace"] = json!(market);
        fields["entry"] = json!(entry);
    }
    if let Some(entry) = catalog_entry {
        fields["catalogEntry"] = entry.clone();
    }
    install::write_receipt_fields(&root, fields).map_err(PluginError::io)?;
    Ok(Staged { root, name })
}

/// Hint for a plugin directory that cannot be moved.
const HELD_OPEN_HINT: &str = "close running Coda engines/sessions that use this plugin (its \
servers may hold files), then retry";

/// Replaces `dest` with `new`: the old directory is moved aside first and
/// restored if the new one cannot be moved in. Returns warnings (an old
/// directory that could not be deleted; a later change sweeps it).
fn swap_in(new: &Path, dest: &Path) -> Result<Vec<String>, PluginError> {
    swap_in_with(new, dest, &rename_retrying, &|p| std::fs::remove_dir_all(p))
}

/// `std::fs::rename`, retried on Windows while the error is
/// `PermissionDenied` (up to 5 more times, 100 ms apart): a scanner or an
/// editor briefly holding a file is common there.
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut retries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e)
                if cfg!(windows)
                    && e.kind() == std::io::ErrorKind::PermissionDenied
                    && retries < 5 =>
            {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

type RenameFn<'a> = dyn Fn(&Path, &Path) -> std::io::Result<()> + 'a;
type RemoveFn<'a> = dyn Fn(&Path) -> std::io::Result<()> + 'a;

fn swap_in_with(
    new: &Path,
    dest: &Path,
    rename: &RenameFn<'_>,
    remove: &RemoveFn<'_>,
) -> Result<Vec<String>, PluginError> {
    let file_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let old = dest.with_file_name(format!(
        ".old-{file_name}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    rename(dest, &old).map_err(|e| {
        PluginError::io(format!("cannot move {} aside: {e}", dest.display()))
            .with_hint(HELD_OPEN_HINT)
    })?;
    if let Err(e) = rename(new, dest) {
        return Err(match rename(&old, dest) {
            Ok(()) => PluginError::io(format!("cannot move the new checkout into place: {e}"))
                .with_hint(HELD_OPEN_HINT),
            Err(restore) => PluginError::io(format!(
                "cannot move the new checkout into place ({e}), and restoring the previous \
                 version failed ({restore}): it is at {}",
                old.display()
            ))
            .with_hint(format!(
                "move {} back to {} by hand",
                old.display(),
                dest.display()
            )),
        });
    }
    let mut warnings = Vec::new();
    if let Err(e) = remove(&old) {
        warnings.push(format!(
            "cannot delete the previous version at {}: {e}; a later plugin change removes it",
            old.display()
        ));
    }
    Ok(warnings)
}

/// Leftovers older than this are swept; younger ones may belong to an
/// operation still running in another process.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Deletes `.old-*` and `.staging-*` directories directly under `dirs`
/// last modified at least `max_age` before `now`. Errors are ignored.
fn sweep_stale(dirs: &[PathBuf], max_age: std::time::Duration, now: std::time::SystemTime) {
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with(".old-") || name.starts_with(".staging-")) {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= max_age);
            if stale && entry.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let v = map.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    v.as_object_mut().expect("object")
}

fn array<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Vec<Value> {
    let v = map.entry(key).or_insert_with(|| Value::Array(Vec::new()));
    if !v.is_array() {
        *v = Value::Array(Vec::new());
    }
    v.as_array_mut().expect("array")
}

fn approval_of(status: &PluginStatus) -> ApprovalOutcome {
    ApprovalOutcome {
        state: status.trust.clone(),
        pending: status.pending_approval.clone(),
        approved: Vec::new(),
    }
}

fn aggregate_approval(plugins: &[PluginStatus]) -> ApprovalOutcome {
    let pending: Vec<PendingComponent> = plugins
        .iter()
        .flat_map(|p| p.pending_approval.iter().cloned())
        .collect();
    let state = if !pending.is_empty() {
        "pending"
    } else if plugins.iter().any(|p| p.trust != "notRequired") {
        "approved"
    } else {
        "notRequired"
    };
    ApprovalOutcome {
        state: state.into(),
        pending,
        approved: Vec::new(),
    }
}

/// Checks that `dir` offers plugins; returns the catalog `name`, if any.
fn validate_marketplace_dir(
    dir: &Path,
    locality: catalog::Locality,
) -> Result<Option<String>, PluginError> {
    match catalog::read(dir, locality) {
        Err(e) => Err(PluginError::new(PluginErrorKind::InvalidCatalog, e)),
        Ok(Some(c)) => Ok(c.name),
        Ok(None)
            if !super::plugin_children(&dir.join("plugins")).is_empty()
                || manifest::manifest_path(dir).is_some() =>
        {
            Ok(None)
        }
        Ok(None) => Err(PluginError::new(
            PluginErrorKind::InvalidCatalog,
            "not a marketplace: no .claude-plugin/marketplace.json or \
             .github/plugin/marketplace.json, no plugins/<name>/ plugin directories and no plugin.json",
        )),
    }
}

fn marketplace_status(
    m: &MarketplaceRef,
    set: &PluginSet,
    remote: &BTreeSet<(String, String)>,
) -> MarketplaceStatus {
    let (kind, url) = match &m.kind {
        MarketplaceKind::Directory => ("directory", None),
        MarketplaceKind::Git { url } => ("git", Some(url.clone())),
    };
    let available = m.path.is_dir();
    let commit = (url.is_some() && available && m.path.join(".git").exists())
        .then(|| install::head_commit(&m.path).ok())
        .flatten();
    let (plugins, errors) = if available {
        catalog_entries(m, set, remote)
    } else {
        let error = match &m.kind {
            MarketplaceKind::Directory => {
                format!("marketplace '{}' not found at {}", m.id, m.path.display())
            }
            MarketplaceKind::Git { .. } => format!(
                "marketplace '{}' is not cloned yet; run `coda plugin marketplace update {}`",
                m.id, m.id
            ),
        };
        (Vec::new(), vec![error])
    };
    MarketplaceStatus {
        id: m.id.clone(),
        kind: kind.into(),
        path: m.path.to_string_lossy().into_owned(),
        url,
        git_ref: m.git_ref.clone(),
        commit,
        available,
        plugins,
        errors,
        legacy: m.legacy,
    }
}

fn catalog_entries(
    m: &MarketplaceRef,
    set: &PluginSet,
    remote: &BTreeSet<(String, String)>,
) -> (Vec<CatalogEntryStatus>, Vec<String>) {
    let source = PluginSource::Marketplace(m.id.clone());
    let offered: Vec<&PluginDescriptor> =
        set.plugins.iter().filter(|p| p.source == source).collect();
    match catalog::read(&m.path, m.locality()) {
        Ok(Some(cat)) => {
            let entries = cat
                .entries
                .iter()
                .map(|entry| catalog_entry_status(m, entry, &offered, remote))
                .collect();
            (entries, Vec::new())
        }
        Ok(None) => {
            let entries = offered
                .iter()
                .map(|p| CatalogEntryStatus {
                    name: p.name.clone(),
                    version: p.version.clone(),
                    description: p.description.clone(),
                    source_kind: "relative".into(),
                    supported: true,
                    reason: None,
                    installed: p.enabled,
                })
                .collect();
            (entries, Vec::new())
        }
        Err(e) => (Vec::new(), vec![format!("marketplace '{}': {e}", m.id)]),
    }
}

/// Classifies one catalog entry for listing: whether Coda can install it
/// (see [`catalog::EntrySource`]) and whether it is installed.
fn catalog_entry_status(
    m: &MarketplaceRef,
    entry: &CatalogEntry,
    offered: &[&PluginDescriptor],
    remote: &BTreeSet<(String, String)>,
) -> CatalogEntryStatus {
    let text = |k: &str| entry.raw.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut status = CatalogEntryStatus {
        name: entry.name.clone(),
        version: text("version"),
        description: text("description"),
        source_kind: entry.source.kind_label(),
        reason: entry.source.reason().map(str::to_owned),
        ..Default::default()
    };
    match &entry.source {
        EntrySource::Relative(_) => match entry.relative_root(&m.path).expect("relative entry") {
            Ok(root) if root.is_dir() => {
                let root = canonical(&root);
                let plugin = offered.iter().find(|p| p.root == root);
                let entry_manifest = manifest::manifest_path(&root)
                    .is_none()
                    .then(|| manifest::parse(&entry.manifest_value()).err())
                    .flatten();
                if let Some(e) = entry_manifest {
                    status.reason = Some(format!(
                        "no plugin.json and the entry is not a manifest: {e}"
                    ));
                } else {
                    status.supported = true;
                }
                status.installed = plugin.is_some_and(|p| p.enabled);
                if status.version.is_none() {
                    status.version = plugin.and_then(|p| p.version.clone());
                }
                if status.description.is_none() {
                    status.description = plugin.and_then(|p| p.description.clone());
                }
            }
            Ok(root) => status.reason = Some(format!("not found at {}", root.display())),
            Err(e) => status.reason = Some(e),
        },
        EntrySource::Git { .. } if !manifest::is_safe_dir_name(&entry.name) => {
            status.reason = Some(format!(
                "catalog entry name '{}' cannot be used as a directory name",
                entry.name
            ));
        }
        EntrySource::Git { .. } => {
            status.supported = true;
            status.installed = remote.contains(&(m.id.clone(), entry.name.to_ascii_lowercase()));
        }
        EntrySource::Unsupported { .. } | EntrySource::Invalid { .. } => {}
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::test_support::{plugin, write};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};

    struct Env {
        _home: tempfile::TempDir,
        _ws: tempfile::TempDir,
        coda: PathBuf,
        ws: PathBuf,
    }

    impl Env {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            Self {
                coda: home.path().join(".coda"),
                ws: ws.path().to_path_buf(),
                _home: home,
                _ws: ws,
            }
        }

        fn service(&self) -> PluginService {
            PluginService::new(self.coda.clone(), self.ws.clone())
        }

        fn settings_path(&self) -> PathBuf {
            self.coda.join("settings.json")
        }

        fn settings(&self) -> Value {
            std::fs::read_to_string(self.settings_path())
                .map(|t| serde_json::from_str(&t).unwrap())
                .unwrap_or(json!({}))
        }

        fn write_settings(&self, v: &Value) {
            write(
                &self.settings_path(),
                &serde_json::to_string_pretty(v).unwrap(),
            );
        }
    }

    fn has_git() -> bool {
        install::git(None, &["--version"]).is_ok()
    }

    fn commit_all(repo: &Path, message: &str) {
        let g = |args: &[&str]| install::git(Some(repo), args).unwrap();
        if !repo.join(".git").exists() {
            g(&["init", "--quiet"]);
        }
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "-A"]);
        g(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--quiet",
            "-m",
            message,
        ]);
    }

    fn file_url(p: &Path) -> String {
        format!("file://{}", p.to_string_lossy().replace('\\', "/"))
    }

    /// A marketplace offering `alpha` (catalog entry `entry`) under `plugins/alpha`.
    fn market(dir: &Path, catalog_name: &str, entry: &str) {
        plugin(&dir.join("plugins/alpha"), "alpha");
        write(
            &dir.join(".claude-plugin/marketplace.json"),
            &format!(
                r#"{{"name":"{catalog_name}","plugins":[{{"name":"{entry}","source":"./plugins/alpha"}}]}}"#
            ),
        );
    }

    fn add_path(svc: &PluginService, dir: &Path, id: Option<&str>) -> PluginOpResult {
        svc.marketplace_add(&MarketplaceAddParams {
            source: dir.to_string_lossy().into_owned(),
            id: id.map(str::to_owned),
            git_ref: None,
            kind: None,
        })
        .unwrap()
    }

    #[test]
    fn a_directory_marketplace_is_registered_in_place() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "team-cat", "alpha");
        let r = add_path(&env.service(), m.path(), None);
        assert_eq!(r.status, "added");
        assert!(r.reload.required);
        let status = r.marketplace.unwrap();
        assert_eq!(status.id, "team-cat", "the id defaults to the catalog name");
        assert_eq!(status.kind, "directory");
        assert!(status.available);
        assert_eq!(status.plugins.len(), 1);
        assert!(status.plugins[0].supported && !status.plugins[0].installed);
        let entry = &env.settings()["plugins"]["marketplaces"]["team-cat"];
        assert_eq!(entry["source"], "directory");
        assert_eq!(
            Path::new(entry["path"].as_str().unwrap()),
            crate::plugins::canonical(m.path())
        );
        assert!(!env.coda.join("marketplaces/team-cat").exists(), "no clone");
    }

    #[test]
    fn without_a_catalog_the_id_defaults_to_the_directory_name() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        let shop = m.path().join("shop");
        plugin(&shop.join("plugins/alpha"), "alpha");
        let r = add_path(&env.service(), &shop, None);
        assert_eq!(r.marketplace.unwrap().id, "shop");
    }

    #[test]
    fn a_duplicate_id_conflicts() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        add_path(&env.service(), m.path(), Some("one"));
        let err = env
            .service()
            .marketplace_add(&MarketplaceAddParams {
                source: m.path().to_string_lossy().into_owned(),
                id: Some("one".into()),
                git_ref: None,
                kind: None,
            })
            .unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Conflict);
    }

    #[test]
    fn an_invalid_catalog_is_refused_without_writing() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        write(&m.path().join(".claude-plugin/marketplace.json"), "{ nope");
        let svc = env.service();
        let err = add_path_err(&svc, m.path());
        assert_eq!(err.kind, PluginErrorKind::InvalidCatalog);
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"x"}"#,
        );
        assert_eq!(
            add_path_err(&svc, m.path()).kind,
            PluginErrorKind::InvalidCatalog
        );
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            add_path_err(&svc, empty.path()).kind,
            PluginErrorKind::InvalidCatalog
        );
        assert!(!env.settings_path().exists());
    }

    fn add_path_err(svc: &PluginService, dir: &Path) -> PluginError {
        svc.marketplace_add(&MarketplaceAddParams {
            source: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err()
    }

    #[test]
    fn a_git_marketplace_is_cloned_and_registered() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        market(repo.path(), "git-cat", "alpha");
        commit_all(repo.path(), "one");
        let url = file_url(repo.path());
        let r = env
            .service()
            .marketplace_add(&MarketplaceAddParams {
                source: url.clone(),
                ..Default::default()
            })
            .unwrap();
        let status = r.marketplace.unwrap();
        assert_eq!(status.id, "git-cat");
        assert_eq!(status.kind, "git");
        assert!(status.commit.is_some());
        assert!(env
            .coda
            .join("marketplaces/git-cat/.claude-plugin/marketplace.json")
            .is_file());
        assert_eq!(
            env.settings()["plugins"]["marketplaces"]["git-cat"],
            json!({"source": "git", "url": url})
        );
        let leftovers = std::fs::read_dir(env.coda.join("marketplaces"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".staging"))
            .count();
        assert_eq!(leftovers, 0);

        // A new plugin in the repository appears after an update.
        plugin(&repo.path().join("plugins/beta"), "beta");
        write(
            &repo.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"git-cat","plugins":[
                {"name":"alpha","source":"./plugins/alpha"},
                {"name":"beta","source":"./plugins/beta"}]}"#,
        );
        commit_all(repo.path(), "two");
        let r = env.service().marketplace_update(Some("git-cat")).unwrap();
        assert_eq!(r.status, "updated");
        assert_eq!(r.marketplace.unwrap().plugins.len(), 2);
        assert_eq!(
            env.service()
                .marketplace_update(Some("nope"))
                .unwrap_err()
                .kind,
            PluginErrorKind::UnknownMarketplace
        );

        env.service().marketplace_remove("git-cat").unwrap();
        assert!(!env.coda.join("marketplaces/git-cat").exists());
        assert!(env.settings()["plugins"]["marketplaces"]
            .as_object()
            .unwrap()
            .is_empty());
        assert_eq!(
            env.service()
                .marketplace_remove("git-cat")
                .unwrap_err()
                .kind,
            PluginErrorKind::UnknownMarketplace
        );
    }

    #[test]
    fn an_invalid_git_catalog_leaves_no_clone_and_no_settings() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        write(&repo.path().join("README.md"), "nothing here");
        commit_all(repo.path(), "one");
        let err = env
            .service()
            .marketplace_add(&MarketplaceAddParams {
                source: file_url(repo.path()),
                id: Some("bad".into()),
                git_ref: None,
                kind: None,
            })
            .unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::InvalidCatalog);
        let left = std::fs::read_dir(env.coda.join("marketplaces"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(left, 0);
        assert!(!env.settings_path().exists());
    }

    #[test]
    fn a_bad_git_url_is_a_git_error_with_a_hint() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let missing = env.ws.join("no-such-repo.git");
        let err = env
            .service()
            .marketplace_add(&MarketplaceAddParams {
                source: file_url(&missing),
                id: Some("x".into()),
                git_ref: None,
                kind: None,
            })
            .unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Git);
        assert!(err.hint.unwrap().contains("credentials"));
    }

    #[test]
    fn installing_from_a_marketplace_enables_the_plugin() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        let svc = env.service();
        add_path(&svc, m.path(), Some("m"));
        let r = svc.install("alpha@m").unwrap();
        assert_eq!(r.status, "installed");
        let p = r.plugin.unwrap();
        assert_eq!(p.version.as_deref(), Some("1.0.0"));
        assert!(p.enabled);
        assert_eq!(p.source, "marketplace:m");
        assert_eq!(p.components.skills, vec!["alpha:review".to_owned()]);
        assert!(p.requires_new_engine && !p.loaded);
        assert_eq!(r.approval.unwrap().state, "notRequired");
        assert_eq!(env.settings()["plugins"]["enabled"]["alpha"], true);
        let market = svc.marketplace_list().unwrap();
        assert!(market[0].plugins[0].installed);

        // A later engine discovers it and its skill.
        let set = crate::plugins::discover_from_settings(&env.ws, &env.coda, &env.settings());
        assert!(set.find("alpha").unwrap().is_active());
        let skills = crate::skills::discover(&env.ws, &set);
        assert!(skills.iter().any(|s| s.name == "alpha:review"));
    }

    #[test]
    fn a_catalog_entry_name_may_differ_from_the_plugin_name() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha-entry");
        let svc = env.service();
        add_path(&svc, m.path(), Some("m"));
        assert_eq!(
            svc.install("alpha-entry@m").unwrap().plugin.unwrap().name,
            "alpha"
        );
    }

    #[test]
    fn unknown_names_are_reported_with_what_exists() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        let svc = env.service();
        add_path(&svc, m.path(), Some("m"));
        let err = svc.install("nope@m").unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::UnknownPlugin);
        assert!(err.hint.unwrap().contains("alpha"));
        let err = svc.install("alpha@other").unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::UnknownMarketplace);
        assert!(err.hint.unwrap().contains('m'));
        for err in [
            svc.set_enabled("ghost", true).unwrap_err(),
            svc.remove("ghost").unwrap_err(),
            svc.status("ghost").unwrap_err(),
            svc.approve("ghost", &["k".into()]).unwrap_err(),
            svc.update(Some("ghost")).unwrap_err(),
        ] {
            assert_eq!(err.kind, PluginErrorKind::UnknownPlugin, "{err}");
        }
    }

    #[test]
    fn remote_catalog_entries_are_offered_and_other_types_explained() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/alpha"), "alpha");
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"cat","plugins":[
                {"name":"alpha","source":"./plugins/alpha","version":"1.0.0"},
                {"name":"remote","source":{"source":"github","repo":"o/r"}},
                {"name":"pkg","source":{"source":"npm","package":"x"}},
                {"name":"bad","source":{"source":"url","url":"https://x/r.git","sha":"123"}}]}"#,
        );
        let r = add_path(&env.service(), m.path(), Some("m"));
        let plugins = r.marketplace.unwrap().plugins;
        let remote = plugins.iter().find(|p| p.name == "remote").unwrap();
        assert_eq!(remote.source_kind, "github");
        assert!(remote.supported && !remote.installed, "{remote:?}");
        assert!(remote.reason.is_none());
        let pkg = plugins.iter().find(|p| p.name == "pkg").unwrap();
        assert_eq!(pkg.source_kind, "unsupported:npm");
        assert!(!pkg.supported);
        assert!(pkg.reason.as_deref().unwrap().contains("npm sources"));
        let bad = plugins.iter().find(|p| p.name == "bad").unwrap();
        assert_eq!(bad.source_kind, "url");
        assert!(!bad.supported);
        assert!(bad.reason.as_deref().unwrap().contains("40-character"));
    }

    fn exec_plugin(root: &Path) {
        plugin(root, "exec");
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"x"}}}"#,
        );
    }

    #[test]
    fn executable_components_need_an_explicit_approval_by_key() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("exec");
        exec_plugin(&root);
        let svc = env.service();
        let r = svc.install(&root.to_string_lossy()).unwrap();
        assert_eq!(r.status, "approvalRequired");
        let approval = r.approval.unwrap();
        assert_eq!(approval.state, "pending");
        assert_eq!(approval.pending.len(), 1);
        let pending = &approval.pending[0];
        assert_eq!(pending.label, "mcpServer:srv");
        assert!(
            !env.coda.join("plugin-trust.json").exists(),
            "install never approves"
        );

        let set = crate::plugins::discover_from_settings(&env.ws, &env.coda, &env.settings());
        let p = set.find("exec").unwrap();
        assert_eq!(pending.key, trust::approval_key(p, &p.exec[0]));

        let err = svc.approve("exec", &["stale".into()]).unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::ApprovalChanged);
        assert_eq!(
            svc.approve("exec", &[]).unwrap_err().kind,
            PluginErrorKind::ApprovalChanged
        );
        assert!(!env.coda.join("plugin-trust.json").exists());

        let r = svc
            .approve("exec", std::slice::from_ref(&pending.key))
            .unwrap();
        assert_eq!(r.status, "approved");
        assert_eq!(
            r.approval.unwrap().approved,
            vec!["mcpServer:srv".to_owned()]
        );
        assert_eq!(svc.status("exec").unwrap().trust, "approved");

        // A changed definition is pending again, under a new key.
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"y"}}}"#,
        );
        let status = svc.status("exec").unwrap();
        assert_eq!(status.trust, "pending");
        assert_ne!(status.pending_approval[0].key, pending.key);
        assert_eq!(
            svc.approve("exec", std::slice::from_ref(&pending.key))
                .unwrap_err()
                .kind,
            PluginErrorKind::ApprovalChanged
        );
    }

    #[test]
    fn deny_records_nothing() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("exec");
        exec_plugin(&root);
        let svc = env.service();
        svc.install(&root.to_string_lossy()).unwrap();
        let r = svc.deny("exec").unwrap();
        assert_eq!(r.status, "denied");
        assert_eq!(r.approval.unwrap().state, "denied");
        assert!(!r.reload.required);
        assert!(!env.coda.join("plugin-trust.json").exists());
        assert_eq!(svc.status("exec").unwrap().trust, "pending");
    }

    #[test]
    fn disabled_management_refuses_every_change() {
        let env = Env::new();
        env.write_settings(&json!({"theme": "x", "plugins": {"management": "disabled"}}));
        let before = std::fs::read(env.settings_path()).unwrap();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "p");
        let svc = env.service();
        let policy = svc.policy();
        assert!(!policy.enabled);
        assert!(policy.reason.unwrap().contains("plugins.management"));
        for err in [
            svc.install(&src.path().join("p").to_string_lossy())
                .unwrap_err(),
            svc.marketplace_add(&MarketplaceAddParams {
                source: src.path().to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap_err(),
            svc.set_enabled("p", false).unwrap_err(),
            svc.approve("p", &["k".into()]).unwrap_err(),
        ] {
            assert_eq!(err.kind, PluginErrorKind::NotAuthorized, "{err}");
        }
        assert_eq!(std::fs::read(env.settings_path()).unwrap(), before);
        let inv = svc.inventory().unwrap();
        assert!(!inv.management.enabled);
    }

    #[test]
    fn legacy_settings_are_migrated_on_the_first_change() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        env.write_settings(&json!({
            "theme": "dark",
            "marketplaces": {"old": m.path().to_string_lossy()}
        }));
        write(
            &env.coda.join("plugin-state.json"),
            r#"{"disabledPlugins":["x"],"explicitlyEnabled":["y"],"keep":1}"#,
        );
        let before = std::fs::read(env.settings_path()).unwrap();
        let svc = env.service();

        let inv = svc.inventory().unwrap();
        assert!(!inv.migrations_pending.is_empty());
        let legacy = inv.marketplaces.iter().find(|m| m.id == "old").unwrap();
        assert!(legacy.legacy);
        assert_eq!(
            std::fs::read(env.settings_path()).unwrap(),
            before,
            "read-only"
        );

        let r = svc.install("alpha@old").unwrap();
        assert!(
            r.migrated.iter().any(|n| n.contains("'old'")),
            "{:?}",
            r.migrated
        );
        let s = env.settings();
        assert_eq!(s["theme"], "dark");
        assert!(s.get("marketplaces").is_none());
        assert_eq!(s["plugins"]["marketplaces"]["old"]["source"], "directory");
        assert_eq!(s["plugins"]["enabled"]["x"], false);
        assert_eq!(s["plugins"]["enabled"]["y"], true);
        assert_eq!(s["plugins"]["enabled"]["alpha"], true);
        let state: Value = serde_json::from_str(
            &std::fs::read_to_string(env.coda.join("plugin-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state, json!({"keep": 1}));

        assert!(svc.set_enabled("alpha", false).unwrap().migrated.is_empty());
        assert!(svc.inventory().unwrap().migrations_pending.is_empty());
    }

    #[test]
    fn enable_disable_and_remove_a_path_plugin() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "local-one");
        let svc = env.service();
        svc.install(&src.path().join("p").to_string_lossy())
            .unwrap();
        let r = svc.set_enabled("local-one", false).unwrap();
        assert_eq!(r.status, "disabled");
        assert!(r.reload.required);
        assert!(!svc.set_enabled("local-one", false).unwrap().reload.required);
        let r = svc.remove("local-one").unwrap();
        assert_eq!(r.status, "removed");
        assert!(env.settings()["plugins"]["paths"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(src.path().join("p/.claude-plugin/plugin.json").exists());
    }

    #[test]
    fn status_reports_unsupported_manifest_features_and_origin() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("p");
        plugin(&root, "p");
        write(
            &root.join(".claude-plugin/plugin.json"),
            r#"{"name":"p","outputStyles":"./styles","keywords":["k"]}"#,
        );
        let svc = env.service();
        svc.install(&root.to_string_lossy()).unwrap();
        let s = svc.status("p").unwrap();
        assert_eq!(s.unsupported, vec!["outputStyles".to_owned()]);
        assert_eq!(s.origin.unwrap().kind, "path");
    }

    #[test]
    fn the_loaded_snapshot_drives_requires_new_engine() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "p");
        env.service()
            .install(&src.path().join("p").to_string_lossy())
            .unwrap();
        let set = crate::plugins::discover_from_settings(&env.ws, &env.coda, &env.settings());
        let trust = PluginTrustStore::load(&env.coda);
        let svc = env
            .service()
            .with_loaded(LoadedSnapshot::capture(&set, &trust));
        let s = svc.status("p").unwrap();
        assert!(s.loaded && !s.requires_new_engine);
        assert_eq!(s.loaded_version.as_deref(), Some("1.0.0"));
        let r = svc.set_enabled("p", false).unwrap();
        assert!(r.plugin.unwrap().requires_new_engine);

        let empty = env
            .service()
            .with_loaded(LoadedSnapshot::capture(&PluginSet::empty(), &trust));
        assert!(!empty.status("p").unwrap().loaded);
    }

    #[test]
    fn a_git_marketplace_may_be_pinned_to_a_commit() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        market(repo.path(), "pinned", "alpha");
        commit_all(repo.path(), "one");
        let first = install::head_commit(repo.path()).unwrap();
        write(&repo.path().join("later.txt"), "later");
        commit_all(repo.path(), "two");
        let r = env
            .service()
            .marketplace_add(&MarketplaceAddParams {
                source: file_url(repo.path()),
                id: None,
                git_ref: Some(first.clone()),
                kind: Some(MarketplaceSourceKind::Git),
            })
            .unwrap();
        let m = r.marketplace.unwrap();
        assert_eq!(m.commit.as_deref(), Some(first.as_str()));
        assert_eq!(m.git_ref.as_deref(), Some(first.as_str()));
    }

    fn add(
        svc: &PluginService,
        source: &str,
        id: Option<&str>,
        kind: Option<MarketplaceSourceKind>,
    ) -> Result<PluginOpResult, PluginError> {
        svc.marketplace_add(&MarketplaceAddParams {
            source: source.to_owned(),
            id: id.map(str::to_owned),
            git_ref: None,
            kind,
        })
    }

    fn snapshot(env: &Env) -> LoadedSnapshot {
        let set = crate::plugins::discover_from_settings(&env.ws, &env.coda, &env.settings());
        LoadedSnapshot::capture(&set, &PluginTrustStore::load(&env.coda))
    }

    #[test]
    fn removing_a_directory_marketplace_never_deletes_its_files() {
        let env = Env::new();
        let dir = env.coda.join("marketplaces").join("shop");
        market(&dir, "shop", "alpha");
        let svc = env.service();
        add(
            &svc,
            &dir.to_string_lossy(),
            Some("shop"),
            Some(MarketplaceSourceKind::Directory),
        )
        .unwrap();
        let r = svc.marketplace_remove("shop").unwrap();
        assert_eq!(r.status, "unregistered");
        assert!(
            r.warnings.iter().any(|w| w.contains("left in place")),
            "{:?}",
            r.warnings
        );
        assert!(dir.join(".claude-plugin/marketplace.json").is_file());
        assert!(env.settings()["plugins"]["marketplaces"]
            .as_object()
            .unwrap()
            .is_empty());

        // A git entry pointing at a checkout elsewhere is only unregistered,
        // and a directory at the default clone location is left alone too.
        let elsewhere = tempfile::tempdir().unwrap();
        market(elsewhere.path(), "ext", "alpha");
        let default_dir = env.coda.join("marketplaces").join("ext");
        market(&default_dir, "ext", "alpha");
        env.write_settings(&json!({"plugins": {"marketplaces": {"ext": {
            "source": "git", "url": "https://example.com/x.git",
            "path": elsewhere.path().to_string_lossy()
        }}}}));
        let r = svc.marketplace_remove("ext").unwrap();
        assert_eq!(r.status, "unregistered");
        assert!(elsewhere.path().join(".claude-plugin").is_dir());
        assert!(default_dir.join(".claude-plugin").is_dir());
    }

    #[test]
    fn removing_a_marketplace_never_deletes_an_aliased_directory() {
        let env = Env::new();
        let team = env.coda.join("marketplaces").join("team");
        market(&team, "team", "alpha");
        for id in ["team.", "..."] {
            let mut markets = Map::new();
            markets.insert(
                id.to_owned(),
                json!({"source": "git", "url": "https://example.com/x.git"}),
            );
            env.write_settings(&json!({"plugins": {"marketplaces": markets}}));
            let r = env.service().marketplace_remove(id).unwrap();
            assert_eq!(r.status, "unregistered", "{id}");
            assert!(
                team.join(".claude-plugin/marketplace.json").is_file(),
                "{id}"
            );
        }
    }

    #[test]
    fn reload_advice_follows_the_snapshot_for_every_change() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "p");
        let svc = env.service();
        svc.install(&src.path().join("p").to_string_lossy())
            .unwrap();
        let loaded = env.service().with_loaded(snapshot(&env));
        svc.set_enabled("p", false).unwrap();
        let r = loaded.set_enabled("p", false).unwrap();
        assert!(
            r.reload.required,
            "unchanged on disk, but not what is loaded"
        );
        let r = loaded.set_enabled("p", true).unwrap();
        assert!(!r.reload.required, "back to what is loaded");

        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        let r = add(&loaded, &m.path().to_string_lossy(), Some("m"), None).unwrap();
        assert!(
            !r.reload.required,
            "nothing the marketplace offers is enabled"
        );
        let r = loaded.marketplace_remove("m").unwrap();
        assert!(!r.reload.required);

        add(&svc, &m.path().to_string_lossy(), Some("m"), None).unwrap();
        svc.install("alpha@m").unwrap();
        let loaded = env.service().with_loaded(snapshot(&env));
        let r = loaded.marketplace_remove("m").unwrap();
        assert!(r.reload.required, "a loaded plugin went away");
        let r = add(&loaded, &m.path().to_string_lossy(), Some("m"), None).unwrap();
        assert!(!r.reload.required, "alpha is back as it was loaded");

        // Without a snapshot every marketplace change asks.
        assert!(svc.marketplace_remove("m").unwrap().reload.required);
    }

    #[test]
    fn path_entries_are_compared_after_expanding_home() {
        let root = crate::plugins::canonical(&coda_auth::coda_home().join("no-such-plugin-dir"));
        assert!(is_path_entry("~/no-such-plugin-dir", &root));
        assert!(!is_path_entry("~/other-dir", &root));
        let dir = tempfile::tempdir().unwrap();
        let canon = crate::plugins::canonical(dir.path());
        assert!(is_path_entry(&dir.path().to_string_lossy(), &canon));
    }

    #[test]
    fn local_origins_match_in_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().to_string_lossy().into_owned();
        assert!(same_origin(&plain, &file_url(dir.path())));
        assert!(same_origin(&plain.replace('\\', "/"), &plain));
        #[cfg(windows)]
        assert!(same_origin(&plain.to_uppercase(), &plain));
        let other = tempfile::tempdir().unwrap();
        assert!(!same_origin(&plain, &other.path().to_string_lossy()));
        assert!(same_origin("https://x/r.git", " https://x/r.git "));
        assert!(!same_origin("https://x/r.git", "https://x/s.git"));
    }

    #[test]
    fn a_local_repository_added_as_git_can_be_updated() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        market(repo.path(), "cat", "alpha");
        commit_all(repo.path(), "one");
        let svc = env.service();
        add(
            &svc,
            &repo.path().to_string_lossy(),
            Some("local"),
            Some(MarketplaceSourceKind::Git),
        )
        .unwrap();
        plugin(&repo.path().join("plugins/beta"), "beta");
        write(
            &repo.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"cat","plugins":[
                {"name":"alpha","source":"./plugins/alpha"},
                {"name":"beta","source":"./plugins/beta"}]}"#,
        );
        commit_all(repo.path(), "two");
        let r = svc.marketplace_update(Some("local")).unwrap();
        assert_eq!(r.status, "updated");
        assert_eq!(r.marketplace.unwrap().plugins.len(), 2);
    }

    #[test]
    fn a_checkout_the_user_manages_is_never_reset() {
        let env = Env::new();
        let elsewhere = tempfile::tempdir().unwrap();
        market(elsewhere.path(), "ext", "alpha");
        env.write_settings(&json!({"plugins": {"marketplaces": {"ext": {
            "source": "git", "url": "https://example.com/x.git",
            "path": elsewhere.path().to_string_lossy()
        }}}}));
        let err = env.service().marketplace_update(Some("ext")).unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Unsupported);
        assert!(err.message.contains("update it yourself"), "{err}");
    }

    #[test]
    fn a_managed_clone_with_another_origin_is_not_reset() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        market(repo.path(), "cat", "alpha");
        commit_all(repo.path(), "one");
        let svc = env.service();
        add(&svc, &file_url(repo.path()), Some("m"), None).unwrap();
        let mut s = env.settings();
        s["plugins"]["marketplaces"]["m"]["url"] = json!("https://example.com/other.git");
        env.write_settings(&s);
        let err = svc.marketplace_update(Some("m")).unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Conflict, "{err}");
    }

    #[test]
    fn a_hand_placed_user_plugin_is_not_deleted() {
        let env = Env::new();
        let root = env.coda.join("plugins").join("hand");
        plugin(&root, "hand");
        let err = env.service().remove("hand").unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Unsupported);
        assert!(err.message.contains("delete"), "{err}");
        assert!(root.join(".claude-plugin/plugin.json").is_file());

        // A receipt that is not a git receipt written by Coda does not count.
        write(&root.join(install::RECEIPT_FILE), r#"{"source":"local"}"#);
        assert_eq!(
            env.service().remove("hand").unwrap_err().kind,
            PluginErrorKind::Unsupported
        );
        assert!(root.is_dir());
    }

    #[test]
    fn the_source_kind_decides_between_reading_in_place_and_cloning() {
        let env = Env::new();
        let svc = env.service();
        let missing = env.ws.join("missing");
        for (source, kind) in [
            (missing.to_string_lossy().into_owned(), None),
            ("./missing".to_owned(), None),
            ("~/missing-dir".to_owned(), None),
            ("not a source!".to_owned(), None),
            ("o/r".to_owned(), Some(MarketplaceSourceKind::Directory)),
            (
                "https://example.com/r.git".to_owned(),
                Some(MarketplaceSourceKind::Directory),
            ),
        ] {
            let err = add(&svc, &source, Some("x"), kind).unwrap_err();
            assert_eq!(err.kind, PluginErrorKind::InvalidParams, "{source}: {err}");
        }
        assert!(!env.coda.join("marketplaces").exists(), "nothing cloned");
        assert!(!env.settings_path().exists());
    }

    #[test]
    fn a_local_repository_given_as_git_is_cloned() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        market(repo.path(), "cat", "alpha");
        commit_all(repo.path(), "one");
        let svc = env.service();
        let path = repo.path().to_string_lossy().into_owned();
        add(
            &svc,
            &path,
            Some("cloned"),
            Some(MarketplaceSourceKind::Git),
        )
        .unwrap();
        let entry = &env.settings()["plugins"]["marketplaces"]["cloned"];
        assert_eq!(entry["source"], "git");
        assert!(env
            .coda
            .join("marketplaces/cloned/.claude-plugin/marketplace.json")
            .is_file());

        // Auto-detected, an absolute path is read in place.
        add(&svc, &path, Some("inplace"), None).unwrap();
        assert_eq!(
            env.settings()["plugins"]["marketplaces"]["inplace"]["source"],
            "directory"
        );
        assert!(!env.coda.join("marketplaces/inplace").exists());
    }

    #[test]
    fn new_directory_names_avoid_windows_pitfalls() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        let svc = env.service();
        for id in ["CON", "nul.x", "team.", "com1"] {
            let err = add(&svc, &m.path().to_string_lossy(), Some(id), None).unwrap_err();
            assert_eq!(err.kind, PluginErrorKind::InvalidParams, "{id}: {err}");
        }
        // A catalog name that is unsafe falls back to the directory name.
        let dir = m.path().join("shop");
        market(&dir, "aux", "alpha");
        assert_eq!(
            add(&svc, &dir.to_string_lossy(), None, None)
                .unwrap()
                .marketplace
                .unwrap()
                .id,
            "shop"
        );
    }

    #[test]
    fn a_git_plugin_with_an_unsafe_name_is_refused() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(repo.path(), "aux");
        commit_all(repo.path(), "one");
        let err = env.service().install(&file_url(repo.path())).unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::InvalidParams, "{err}");
        let left = std::fs::read_dir(env.coda.join("plugins"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(left, 0);
    }

    #[test]
    fn installing_an_unsupported_catalog_entry_is_an_unsupported_source() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/alpha"), "alpha");
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"cat","plugins":[
                {"name":"alpha","source":"./plugins/alpha"},
                {"name":"pkg","source":{"source":"npm","package":"x"}}]}"#,
        );
        let svc = env.service();
        add_path(&svc, m.path(), Some("m"));
        let err = svc.install("pkg@m").unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::UnsupportedSource, "{err}");
        assert!(err.message.contains("npm sources"), "{err}");
    }

    #[test]
    fn status_reports_descriptor_level_unsupported_features() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("p");
        plugin(&root, "p");
        write(
            &root.join("hooks/hooks.json"),
            r#"{"version":1,"hooks":{"sessionStart":[{"type":"command","bash":"x"}]}}"#,
        );
        let svc = env.service();
        let r = svc.install(&root.to_string_lossy()).unwrap();
        let p = r.plugin.unwrap();
        assert!(
            p.unsupported
                .iter()
                .any(|u| u.contains("Copilot CLI hook format")),
            "{:?}",
            p.unsupported
        );
        assert!(p.pending_approval.is_empty(), "{:?}", p.pending_approval);
        assert_eq!(r.status, "installed");
    }

    #[test]
    fn management_is_enabled_only_when_absent_or_enabled() {
        let env = Env::new();
        let svc = env.service();
        assert!(svc.policy().enabled, "no settings file");
        for value in [json!("enabled"), json!(" Enabled ")] {
            env.write_settings(&json!({"plugins": {"management": value}}));
            assert!(svc.policy().enabled, "{value}");
        }
        env.write_settings(&json!({"theme": "x"}));
        assert!(svc.policy().enabled);
        for (value, shown) in [
            (json!(false), "false"),
            (json!("off"), "off"),
            (json!(1), "1"),
            (json!(null), "null"),
        ] {
            env.write_settings(&json!({"plugins": {"management": value}}));
            let policy = svc.policy();
            assert!(!policy.enabled, "{value}");
            assert!(policy.reason.unwrap().contains(shown), "{value}");
        }
        write(&env.settings_path(), "{ not json");
        let policy = svc.policy();
        assert!(!policy.enabled);
        let reason = policy.reason.unwrap();
        assert!(reason.contains("is not valid JSON"), "{reason}");
        assert_eq!(
            svc.set_enabled("x", true).unwrap_err().kind,
            PluginErrorKind::NotAuthorized
        );
    }

    #[test]
    fn settings_errors_are_summarised() {
        let env = Env::new();
        write(&env.settings_path(), "{ not json");
        let err = env.service().inventory().unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Io);
        assert!(err.message.ends_with("is not valid JSON"), "{err}");
    }

    #[test]
    fn the_snapshot_decides_whether_a_change_needs_a_new_engine() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("exec");
        exec_plugin(&root);
        let svc = env.service();
        svc.install(&root.to_string_lossy()).unwrap();
        svc.set_enabled("exec", false).unwrap();
        let key = svc.status("exec").unwrap().pending_approval[0].key.clone();

        let loaded = env.service().with_loaded(snapshot(&env));
        let r = loaded.approve("exec", &[key]).unwrap();
        assert!(
            !r.reload.required,
            "approving a disabled plugin changes nothing loaded"
        );

        // Without a snapshot every change asks for a new engine.
        let other = src.path().join("other");
        plugin(&other, "other");
        let r = svc.install(&other.to_string_lossy()).unwrap();
        assert!(r.reload.required);
        let loaded = env.service().with_loaded(snapshot(&env));
        let r = loaded.remove("other").unwrap();
        assert_eq!(r.status, "removed");
        assert!(r.reload.required, "a loaded plugin went away");
        let p = r.plugin.unwrap();
        assert!(!p.enabled && p.requires_new_engine, "{p:?}");
    }

    #[test]
    fn removing_a_marketplace_plugin_disables_it() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        let svc = env.service();
        add_path(&svc, m.path(), Some("m"));
        svc.install("alpha@m").unwrap();
        let r = svc.remove("alpha").unwrap();
        assert_eq!(r.status, "disabled");
        assert!(!r.plugin.unwrap().enabled, "the post-removal state");
        assert!(r.reload.required);
        assert_eq!(env.settings()["plugins"]["enabled"]["alpha"], false);
    }

    #[test]
    fn deny_without_pending_components_says_so() {
        let env = Env::new();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "p");
        let svc = env.service();
        svc.install(&src.path().join("p").to_string_lossy())
            .unwrap();
        let r = svc.deny("p").unwrap();
        assert_eq!(r.operation, "deny");
        assert_eq!(r.status, "nothingPending");
    }

    #[test]
    fn batch_updates_continue_past_failures() {
        if !has_git() {
            return;
        }
        let env = Env::new();
        let svc = env.service();
        let good = tempfile::tempdir().unwrap();
        market(good.path(), "good", "alpha");
        commit_all(good.path(), "one");
        let bad = tempfile::tempdir().unwrap();
        market(bad.path(), "bad", "alpha");
        commit_all(bad.path(), "one");
        add(&svc, &file_url(good.path()), Some("good"), None).unwrap();
        add(&svc, &file_url(bad.path()), Some("bad"), None).unwrap();
        let mut s = env.settings();
        s["plugins"]["marketplaces"]["bad"]["ref"] = json!("no-such-branch");
        env.write_settings(&s);

        let r = svc.marketplace_update(None).unwrap();
        assert_eq!(r.status, "updated");
        assert!(
            r.warnings.iter().any(|w| w.contains("'bad'")),
            "{:?}",
            r.warnings
        );
        assert!(
            r.warnings
                .iter()
                .any(|w| w.contains("updated marketplace 'good'")),
            "{:?}",
            r.warnings
        );
        assert_eq!(
            svc.marketplace_update(Some("bad")).unwrap_err().kind,
            PluginErrorKind::Git
        );

        // Plugins: one install's ref disappears; the other still updates.
        let one = tempfile::tempdir().unwrap();
        plugin(one.path(), "one");
        commit_all(one.path(), "one");
        let two = tempfile::tempdir().unwrap();
        plugin(two.path(), "two");
        commit_all(two.path(), "one");
        svc.install(&file_url(one.path())).unwrap();
        svc.install(&file_url(two.path())).unwrap();
        let receipt = env.coda.join("plugins/two").join(install::RECEIPT_FILE);
        let mut doc: Value =
            serde_json::from_str(&std::fs::read_to_string(&receipt).unwrap()).unwrap();
        doc["ref"] = json!("no-such-branch");
        std::fs::write(&receipt, doc.to_string()).unwrap();
        write(&one.path().join("NOTES.md"), "moved on");
        commit_all(one.path(), "two");
        let r = svc.update(None).unwrap();
        assert!(r.plugins.iter().any(|p| p.name == "one"), "{:?}", r.plugins);
        assert!(
            r.warnings.iter().any(|w| w.contains("'two'")),
            "{:?}",
            r.warnings
        );
        assert_eq!(
            svc.update(Some("two")).unwrap_err().kind,
            PluginErrorKind::Git
        );
    }

    fn dirs_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn stale_leftovers_are_swept_only_once_an_hour_old() {
        let dir = tempfile::tempdir().unwrap();
        for n in [".old-p-1", ".staging-2", "keep", ".other"] {
            std::fs::create_dir_all(dir.path().join(n).join("x")).unwrap();
        }
        let dirs = [dir.path().to_path_buf(), dir.path().join("missing")];
        let now = std::time::SystemTime::now();
        sweep_stale(&dirs, STALE_AFTER, now);
        assert_eq!(dirs_in(dir.path()).len(), 4, "fresh leftovers may be in use");
        sweep_stale(
            &dirs,
            STALE_AFTER,
            now + std::time::Duration::from_secs(2 * 60 * 60),
        );
        assert_eq!(dirs_in(dir.path()), vec![".other", "keep"]);
    }

    /// A fresh staging directory (another operation's) survives a change.
    #[test]
    fn a_change_keeps_fresh_staging_directories() {
        let env = Env::new();
        let staging = env.coda.join("plugins/.staging-busy");
        std::fs::create_dir_all(&staging).unwrap();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "p");
        env.service()
            .install(&src.path().join("p").to_string_lossy())
            .unwrap();
        assert!(staging.is_dir());
    }

    fn swap_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("p");
        let new = dir.path().join("new");
        write(&dest.join("v"), "old");
        write(&new.join("v"), "new");
        (dir, dest, new)
    }

    fn denied() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "held open")
    }

    #[test]
    fn a_plugin_that_cannot_be_moved_aside_asks_to_close_engines() {
        let (_dir, dest, new) = swap_fixture();
        let err = swap_in_with(&new, &dest, &|_, _| Err(denied()), &|_| Ok(())).unwrap_err();
        assert!(err.message.contains("aside"), "{err}");
        assert!(
            err.hint
                .as_deref()
                .unwrap()
                .contains("close running Coda engines/sessions that use this plugin"),
            "{err:?}"
        );
        assert_eq!(std::fs::read_to_string(dest.join("v")).unwrap(), "old");
    }

    #[test]
    fn a_failed_swap_restores_the_previous_version() {
        let (_dir, dest, new) = swap_fixture();
        let calls = std::cell::Cell::new(0);
        let rename = |from: &Path, to: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                Err(denied())
            } else {
                std::fs::rename(from, to)
            }
        };
        let err = swap_in_with(&new, &dest, &rename, &|_| Ok(())).unwrap_err();
        assert!(err.message.contains("cannot move the new checkout"), "{err}");
        assert_eq!(std::fs::read_to_string(dest.join("v")).unwrap(), "old");
    }

    #[test]
    fn a_failed_restore_names_the_old_directory() {
        let (dir, dest, new) = swap_fixture();
        let calls = std::cell::Cell::new(0);
        let rename = |from: &Path, to: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                std::fs::rename(from, to)
            } else {
                Err(denied())
            }
        };
        let err = swap_in_with(&new, &dest, &rename, &|_| Ok(())).unwrap_err();
        let old = dirs_in(dir.path())
            .into_iter()
            .find(|n| n.starts_with(".old-p-"))
            .expect("the previous version was moved aside");
        assert!(err.message.contains(&old), "{err}");
        assert!(err.message.contains("restoring the previous version failed"), "{err}");
        assert!(err.hint.as_deref().unwrap().contains("by hand"), "{err:?}");
    }

    #[test]
    fn an_old_directory_that_cannot_be_deleted_is_a_warning() {
        let (_dir, dest, new) = swap_fixture();
        let warnings = swap_in_with(&new, &dest, &|a, b| std::fs::rename(a, b), &|_| {
            Err(denied())
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("v")).unwrap(), "new");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(".old-p-"), "{warnings:?}");
    }

    /// A git marketplace registered with a remote URL whose clone already
    /// exists locally: its catalog may not point at local paths.
    #[test]
    fn a_remote_catalog_cannot_install_local_paths() {
        let env = Env::new();
        let clone = env.coda.join("marketplaces/remote");
        write(
            &clone.join(".claude-plugin/marketplace.json"),
            r#"{"name":"remote","plugins":[
                {"name":"abs","source":{"source":"url","url":"file:///etc/x"}},
                {"name":"dot","source":{"source":"url","url":"."}},
                {"name":"ok","source":{"source":"url","url":"https://example.invalid/ok.git"}}]}"#,
        );
        env.write_settings(&json!({"plugins": {"marketplaces": {
            "remote": {"source": "git", "url": "https://example.invalid/x.git"}
        }}}));
        let svc = env.service();
        let listed = svc
            .marketplace_list()
            .unwrap()
            .into_iter()
            .find(|m| m.id == "remote")
            .unwrap();
        for name in ["abs", "dot"] {
            let e = listed.plugins.iter().find(|p| p.name == name).unwrap();
            assert!(!e.supported, "{name}");
            assert_eq!(
                e.reason.as_deref(),
                Some("a remote catalog may not point at local paths"),
                "{name}"
            );
            let err = svc.install(&format!("{name}@remote")).unwrap_err();
            assert_eq!(err.kind, PluginErrorKind::UnsupportedSource, "{err}");
        }
        assert!(listed.plugins.iter().find(|p| p.name == "ok").unwrap().supported);
    }

    /// In a local marketplace a relative URL is the marketplace's own
    /// directory, whatever the engine's working directory is.
    #[test]
    fn a_local_catalog_installs_relative_urls_from_its_root() {
        if !has_git() {
            eprintln!("skipping: git not available");
            return;
        }
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        let repo = m.path().join("repo");
        plugin(&repo, "beta");
        commit_all(&repo, "one");
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"loc","plugins":[{"name":"beta","source":{"source":"url","url":"./repo"}}]}"#,
        );
        let svc = env.service();
        add_path(&svc, m.path(), None);
        let p = svc.install("beta@loc").unwrap().plugin.unwrap();
        assert!(p.enabled);
        let receipt = install::read_receipt(&env.coda.join("plugins/beta")).unwrap();
        assert_eq!(
            Path::new(receipt["url"].as_str().unwrap()),
            crate::plugins::canonical(&repo)
        );
    }

    /// The directory is named after the entry; the manifest name is what
    /// discovery uses, so that is what is enabled, and either name taken is
    /// a conflict.
    #[test]
    fn a_remote_entry_is_enabled_by_its_manifest_name_and_conflicts_on_either() {
        if !has_git() {
            eprintln!("skipping: git not available");
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(repo.path(), "real-name");
        commit_all(repo.path(), "one");
        let m = tempfile::tempdir().unwrap();
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            &json!({"name": "m", "plugins": [{"name": "entry-name",
                "source": {"source": "url", "url": file_url(repo.path())}}]})
            .to_string(),
        );
        let svc = env.service();
        add_path(&svc, m.path(), None);

        let other = tempfile::tempdir().unwrap();
        plugin(&other.path().join("real-name"), "real-name");
        svc.install(&other.path().join("real-name").to_string_lossy())
            .unwrap();
        let err = svc.install("entry-name@m").unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::Conflict, "{err}");
        assert!(!env.coda.join("plugins/entry-name").exists());
        assert!(dirs_in(&env.coda.join("plugins")).is_empty());
        svc.remove("real-name").unwrap();

        let r = svc.install("entry-name@m").unwrap();
        assert!(env.coda.join("plugins/entry-name").is_dir());
        assert_eq!(r.plugin.unwrap().name, "real-name");
        assert_eq!(env.settings()["plugins"]["enabled"]["real-name"], true);
        assert!(
            r.warnings
                .iter()
                .any(|w| w.contains("'entry-name'") && w.contains("'real-name'")),
            "{:?}",
            r.warnings
        );
        assert_eq!(
            svc.install("entry-name@m").unwrap_err().kind,
            PluginErrorKind::Conflict
        );
    }

    #[test]
    fn a_git_entry_with_an_unusable_directory_name_is_not_supported() {
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"m","plugins":[{"name":"con","source":{"source":"url","url":"https://x/r.git"}}]}"#,
        );
        let r = add_path(&env.service(), m.path(), None);
        let e = &r.marketplace.unwrap().plugins[0];
        assert!(!e.supported);
        assert!(
            e.reason.as_deref().unwrap().contains("directory name"),
            "{e:?}"
        );
    }

    #[test]
    fn a_git_install_at_a_commit_checks_that_commit_out() {
        if !has_git() {
            eprintln!("skipping: git not available");
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(repo.path(), "pinned");
        commit_all(repo.path(), "one");
        let first = install::head_commit(repo.path()).unwrap();
        write(&repo.path().join("NOTES.md"), "two");
        commit_all(repo.path(), "two");
        let svc = env.service();
        svc.install(&format!("{}#{first}", file_url(repo.path())))
            .unwrap();
        let root = env.coda.join("plugins/pinned");
        assert_eq!(install::head_commit(&root).unwrap(), first);
        assert!(!root.join("NOTES.md").exists());

        let r = svc.update(Some("pinned")).unwrap();
        assert_eq!(r.status, "unchanged", "{r:?}");
        let err = svc
            .install(&format!("{}#a..b", file_url(repo.path())))
            .unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::InvalidParams, "{err}");
    }

    /// An install already at the target commit is not cloned again.
    #[test]
    fn an_install_at_the_target_commit_is_unchanged() {
        if !has_git() {
            eprintln!("skipping: git not available");
            return;
        }
        let env = Env::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(repo.path(), "same");
        commit_all(repo.path(), "one");
        let svc = env.service();
        svc.install(&file_url(repo.path())).unwrap();
        let receipt = || install::read_receipt(&env.coda.join("plugins/same")).unwrap();
        let before = receipt();
        let r = svc.update(Some("same")).unwrap();
        assert_eq!(r.status, "unchanged", "{r:?}");
        assert!(!r.reload.required);
        assert_eq!(receipt()["installedAt"], before["installedAt"]);
        let r = svc.update(None).unwrap();
        assert_eq!(r.status, "unchanged", "{r:?}");
        assert!(r.plugins.is_empty(), "{:?}", r.plugins);

        write(&repo.path().join("NOTES.md"), "two");
        commit_all(repo.path(), "two");
        assert_eq!(svc.update(Some("same")).unwrap().status, "updated");
        assert_eq!(
            receipt()["commit"],
            json!(install::head_commit(repo.path()).unwrap())
        );
    }

    /// Updating plugins refreshes git marketplaces first, so a moved
    /// marketplace's enabled plugins are reported (and re-approved).
    #[test]
    fn updating_everything_refreshes_git_marketplaces_first() {
        if !has_git() {
            eprintln!("skipping: git not available");
            return;
        }
        let env = Env::new();
        let m = tempfile::tempdir().unwrap();
        market(m.path(), "cat", "alpha");
        commit_all(m.path(), "one");
        let svc = env.service();
        add(&svc, &file_url(m.path()), Some("mk"), None).unwrap();
        svc.install("alpha@mk").unwrap();
        assert_eq!(svc.update(None).unwrap().status, "unchanged");

        write(
            &m.path().join("plugins/alpha/.mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"x"}}}"#,
        );
        commit_all(m.path(), "two");
        let r = svc.update(None).unwrap();
        assert!(
            r.warnings.iter().any(|w| w == "updated marketplace 'mk'"),
            "{:?}",
            r.warnings
        );
        assert_eq!(r.status, "approvalRequired", "{r:?}");
        assert!(r.plugins.iter().any(|p| p.name == "alpha"));
        assert!(env
            .coda
            .join("marketplaces/mk/plugins/alpha/.mcp.json")
            .is_file());
    }
}
