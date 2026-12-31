//! Ecosystem compatibility: real marketplace shapes (Claude Code's official
//! catalog and GitHub's Copilot CLI catalog, trimmed; see
//! `tests/fixtures/compat/README.md`) driven through `PluginService`.

coda_test_home::guard!();

use std::path::{Path, PathBuf};

use coda_serve::plugins::install;
use coda_serve::plugins::service::{
    MarketplaceAddParams, MarketplaceSourceKind, PluginErrorKind, PluginService, PluginStatus,
};
use serde_json::{json, Value};

const CLAUDE_OFFICIAL_SHA: &str = "99f40fddc9a3945daac1137a3298822f86c09861";
const COPILOT_PLUGINS_SHA: &str = "b0216dbc8f6f7ac1cfce85e925dfa5d5e423876a";

fn has_git() -> bool {
    install::git(None, &["--version"]).is_ok()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/compat")
        .join(name)
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap().flatten() {
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).unwrap();
        }
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let mut all = vec![
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "tag.gpgsign=false",
    ];
    all.extend_from_slice(args);
    install::git(Some(repo), &all).unwrap()
}

/// Commits everything on `main` (initialising the repository first) and
/// returns the new commit. Signing is off: a developer's
/// `commit.gpgsign`/`tag.gpgsign` must not make the fixtures prompt or fail.
fn commit_all(repo: &Path, message: &str) -> String {
    if !repo.join(".git").exists() {
        git(repo, &["init", "--quiet"]);
        git(repo, &["checkout", "--quiet", "-B", "main"]);
    }
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "--quiet", "--allow-empty", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

fn file_url(p: &Path) -> String {
    format!("file://{}", p.to_string_lossy().replace('\\', "/"))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

/// A git repository made from `fixtures/compat/<name>`.
fn repo_from(scratch: &Path, name: &str) -> (PathBuf, String) {
    let dir = scratch.join(name.replace(['/', '\\'], "-"));
    copy_dir(&fixture(name), &dir);
    let commit = commit_all(&dir, "fixture");
    (dir, commit)
}

struct Env {
    _home: tempfile::TempDir,
    _ws: tempfile::TempDir,
    scratch: tempfile::TempDir,
    coda: PathBuf,
    ws: PathBuf,
    svc: PluginService,
}

impl Env {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let coda = home.path().join(".coda");
        Self {
            svc: PluginService::new(coda.clone(), ws.path().to_path_buf()),
            coda,
            ws: ws.path().to_path_buf(),
            scratch: tempfile::tempdir().unwrap(),
            _home: home,
            _ws: ws,
        }
    }

    fn add_git(&self, repo: &Path) -> String {
        let r = self
            .svc
            .marketplace_add(&MarketplaceAddParams {
                source: file_url(repo),
                id: None,
                git_ref: None,
                kind: Some(MarketplaceSourceKind::Git),
            })
            .unwrap();
        r.marketplace.unwrap().id
    }

    fn settings(&self) -> Value {
        std::fs::read_to_string(self.coda.join("settings.json"))
            .map(|t| serde_json::from_str(&t).unwrap())
            .unwrap_or(json!({}))
    }

    /// Skill names a newly started engine would discover.
    fn engine_skills(&self) -> Vec<String> {
        let set =
            coda_serve::plugins::discover_from_settings(&self.ws, &self.coda, &self.settings());
        coda_serve::skills::discover(&self.ws, &set)
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    fn entry_kinds(&self, id: &str) -> Vec<(String, String, bool, Option<String>)> {
        let market = self
            .svc
            .marketplace_list()
            .unwrap()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap();
        assert!(market.errors.is_empty(), "{:?}", market.errors);
        market
            .plugins
            .into_iter()
            .map(|p| (p.name, p.source_kind, p.supported, p.reason))
            .collect()
    }
}

/// The official Claude catalog with its `url` and `git-subdir` entries
/// pointing at local repositories. The pinned commits are the first commit
/// of each; both branches then move on.
struct ClaudeMarket {
    market: PathBuf,
    ai: PathBuf,
    ai_pinned: String,
    crunch: PathBuf,
    crunch_pinned: String,
}

fn claude_market(env: &Env) -> ClaudeMarket {
    let scratch = env.scratch.path();
    let (ai, ai_pinned) = repo_from(scratch, "remote-repos/ai-plugins");
    std::fs::write(ai.join("skills/scan/SKILL.md"), "moved on\n").unwrap();
    commit_all(&ai, "branch moves on");
    let (crunch, crunch_pinned) = repo_from(scratch, "remote-repos/claude-plugins-42crunch");
    git(&crunch, &["tag", "v1.5.5"]);
    commit_all(&crunch, "branch moves on");

    let market = scratch.join("claude-plugins-official");
    copy_dir(&fixture("claude-plugins-official"), &market);
    let catalog = market.join(".claude-plugin/marketplace.json");
    let mut doc = read_json(&catalog);
    let entries = doc["plugins"].as_array_mut().unwrap();
    assert_eq!(entries[1]["source"]["source"], "url");
    entries[1]["source"]["url"] = json!(file_url(&ai));
    entries[1]["source"]["sha"] = json!(ai_pinned);
    assert_eq!(entries[2]["source"]["source"], "git-subdir");
    entries[2]["source"]["url"] = json!(file_url(&crunch));
    entries[2]["source"]["sha"] = json!(crunch_pinned);
    write_json(&catalog, &doc);
    commit_all(&market, "fixture");
    ClaudeMarket {
        market,
        ai,
        ai_pinned,
        crunch,
        crunch_pinned,
    }
}

fn installed(env: &Env, source: &str) -> PluginStatus {
    env.svc.install(source).unwrap().plugin.unwrap()
}

#[test]
fn the_official_claude_catalog_offers_and_installs_every_supported_kind() {
    if !has_git() {
        eprintln!("skipping: git not available");
        return;
    }
    let env = Env::new();
    let fx = claude_market(&env);
    let id = env.add_git(&fx.market);
    assert_eq!(id, "claude-plugins-official", "the id is the catalog name");

    let kinds = env.entry_kinds(&id);
    let kind = |name: &str| kinds.iter().find(|k| k.0 == name).unwrap().clone();
    assert_eq!(kind("agent-sdk-dev").1, "relative");
    assert!(kind("agent-sdk-dev").2);
    assert_eq!(kind("ai-plugins").1, "url");
    assert!(kind("ai-plugins").2);
    assert_eq!(kind("42crunch-api-security-testing").1, "git-subdir");
    assert!(kind("42crunch-api-security-testing").2);
    let xcode = kind("xcode");
    assert_eq!(xcode.1, "unsupported:command");
    assert!(!xcode.2);
    assert!(xcode.3.unwrap().contains("'command'"));

    // Relative, with plugin.json.
    let sdk = installed(&env, "agent-sdk-dev@claude-plugins-official");
    assert_eq!(sdk.version.as_deref(), Some("1.0.1"));
    assert!(sdk.enabled);
    assert!(!sdk.components.agents.is_empty(), "{:?}", sdk.components);
    assert!(!sdk.components.commands.is_empty(), "{:?}", sdk.components);
    assert!(sdk.unsupported.is_empty(), "{:?}", sdk.unsupported);

    // `url` + `sha`: the pinned commit, not the branch tip.
    let r = env
        .svc
        .install("ai-plugins@claude-plugins-official")
        .unwrap();
    assert_eq!(
        r.status, "approvalRequired",
        "the MCP server needs approval"
    );
    let ai = r.plugin.unwrap();
    assert!(ai.enabled);
    let origin = ai.origin.clone().unwrap();
    assert_eq!(origin.kind, "git");
    assert_eq!(origin.commit.as_deref(), Some(fx.ai_pinned.as_str()));
    assert_eq!(
        origin.marketplace.as_deref(),
        Some("claude-plugins-official")
    );
    assert_eq!(origin.url.as_deref(), Some(file_url(&fx.ai).as_str()));
    let root = env.coda.join("plugins/ai-plugins");
    let receipt = install::read_receipt(&root).unwrap();
    assert_eq!(receipt["commit"], json!(fx.ai_pinned));
    assert_eq!(receipt["sha"], json!(fx.ai_pinned));
    assert_eq!(receipt["entry"], "ai-plugins");
    assert_ne!(
        std::fs::read_to_string(root.join("skills/scan/SKILL.md")).unwrap(),
        "moved on\n"
    );

    // `git-subdir`: only the subdirectory is installed.
    let sub = installed(
        &env,
        "42crunch-api-security-testing@claude-plugins-official",
    );
    assert_eq!(sub.name, "api-security-testing");
    let origin = sub.origin.unwrap();
    assert_eq!(
        origin.subdir.as_deref(),
        Some("plugins/api-security-testing")
    );
    assert_eq!(origin.git_ref.as_deref(), Some("v1.5.5"));
    assert_eq!(origin.commit.as_deref(), Some(fx.crunch_pinned.as_str()));
    let dir = env.coda.join("plugins/42crunch-api-security-testing");
    assert!(dir.join(".claude-plugin/plugin.json").is_file());
    assert!(dir.join("skills/audit/SKILL.md").is_file());
    assert!(!dir.join("plugins").exists() && !dir.join("README.md").exists());
    let leftovers: Vec<String> = std::fs::read_dir(env.coda.join("plugins"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let kinds = env
        .svc
        .marketplace_list()
        .unwrap()
        .remove(0)
        .plugins
        .into_iter()
        .filter(|p| p.installed)
        .map(|p| p.name)
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![
            "agent-sdk-dev",
            "ai-plugins",
            "42crunch-api-security-testing"
        ]
    );

    // `command` sources are refused by name.
    let err = env
        .svc
        .install("xcode@claude-plugins-official")
        .unwrap_err();
    assert_eq!(err.kind, PluginErrorKind::UnsupportedSource, "{err}");

    let skills = env.engine_skills();
    for skill in ["ai-plugins:scan", "api-security-testing:audit"] {
        assert!(skills.iter().any(|s| s == skill), "{skill}: {skills:?}");
    }
    let _ = &fx.crunch;
}

#[test]
fn the_copilot_catalog_installs_entry_manifests_and_reports_copilot_hooks() {
    if !has_git() {
        eprintln!("skipping: git not available");
        return;
    }
    let env = Env::new();
    let scratch = env.scratch.path();
    let (work_iq, _) = repo_from(scratch, "remote-repos/work-iq");
    let market = scratch.join("copilot-plugins");
    copy_dir(&fixture("copilot-plugins"), &market);
    let catalog = market.join(".github/plugin/marketplace.json");
    let mut doc = read_json(&catalog);
    assert_eq!(doc["plugins"][0]["source"]["source"], "github");
    doc["plugins"][0]["source"] =
        json!({"source": "url", "url": file_url(&work_iq), "path": "plugins/workiq"});
    write_json(&catalog, &doc);
    commit_all(&market, "fixture");
    let id = env.add_git(&market);
    assert_eq!(id, "copilot-plugins");

    let kinds = env.entry_kinds(&id);
    assert_eq!(
        kinds
            .iter()
            .map(|k| (k.0.as_str(), k.1.as_str(), k.2))
            .collect::<Vec<_>>(),
        vec![
            ("workiq", "url", true),
            ("spark", "relative", true),
            ("build-perf-cpp", "relative", true),
        ]
    );

    // No plugin.json: the catalog entry is the manifest.
    let spark = installed(&env, "spark@copilot-plugins");
    assert_eq!(spark.version.as_deref(), Some("1.0.0"));
    assert!(spark.enabled);
    assert!(
        spark.notes.iter().any(|n| n.contains("marketplace entry")),
        "{:?}",
        spark.notes
    );
    assert_eq!(
        spark.components.skills,
        vec!["spark:spark-app-template".to_owned()]
    );

    // Copilot CLI hooks are reported, not loaded and not offered for approval.
    let r = env.svc.install("build-perf-cpp@copilot-plugins").unwrap();
    assert_eq!(r.status, "installed");
    let perf = r.plugin.unwrap();
    assert!(
        perf.pending_approval.is_empty(),
        "{:?}",
        perf.pending_approval
    );
    assert!(perf.components.hooks.is_empty(), "{:?}", perf.components);
    assert!(
        perf.unsupported
            .iter()
            .any(|u| u.contains("Copilot CLI hook format")),
        "{:?}",
        perf.unsupported
    );
    assert_eq!(
        perf.components.skills,
        vec!["build-perf-cpp:build-performance-analysis".to_owned()]
    );

    // A `github`-style entry with `path`, using the .github/plugin layout.
    let workiq = installed(&env, "workiq@copilot-plugins");
    assert_eq!(workiq.components.skills, vec!["workiq:workiq".to_owned()]);
    assert_eq!(
        workiq.origin.unwrap().subdir.as_deref(),
        Some("plugins/workiq")
    );

    let skills = env.engine_skills();
    for skill in [
        "spark:spark-app-template",
        "build-perf-cpp:build-performance-analysis",
        "workiq:workiq",
    ] {
        assert!(skills.iter().any(|s| s == skill), "{skill}: {skills:?}");
    }
}

/// A remote plugin without plugin.json keeps its catalog entry in the
/// install receipt, which later engines use as its manifest.
#[test]
fn a_remote_entry_without_plugin_json_is_installed_with_its_entry() {
    if !has_git() {
        eprintln!("skipping: git not available");
        return;
    }
    let env = Env::new();
    let scratch = env.scratch.path();
    let repo = scratch.join("bare-plugin");
    copy_dir(
        &fixture("remote-repos/work-iq/plugins/workiq/skills"),
        &repo.join("skills"),
    );
    commit_all(&repo, "no manifest");
    let market = scratch.join("m");
    std::fs::create_dir_all(market.join(".github/plugin")).unwrap();
    write_json(
        &market.join(".github/plugin/marketplace.json"),
        &json!({"name": "bare", "plugins": [{
            "name": "bare-plugin", "version": "3.1.0", "description": "d",
            "source": {"source": "url", "url": file_url(&repo)}
        }]}),
    );
    commit_all(&market, "fixture");
    env.add_git(&market);

    let p = installed(&env, "bare-plugin@bare");
    assert_eq!(p.version.as_deref(), Some("3.1.0"));
    assert_eq!(p.components.skills, vec!["bare-plugin:workiq".to_owned()]);
    let receipt = install::read_receipt(&env.coda.join("plugins/bare-plugin")).unwrap();
    assert_eq!(receipt["catalogEntry"]["version"], "3.1.0");
    assert!(env
        .engine_skills()
        .iter()
        .any(|s| s == "bare-plugin:workiq"));
}

/// Updating follows the marketplace: a bumped `sha` is checked out, and a
/// changed MCP server definition needs approval again.
#[test]
fn updates_follow_the_catalog_pin_and_re_ask_for_changed_approvals() {
    if !has_git() {
        eprintln!("skipping: git not available");
        return;
    }
    let env = Env::new();
    let fx = claude_market(&env);
    env.add_git(&fx.market);
    let r = env
        .svc
        .install("ai-plugins@claude-plugins-official")
        .unwrap();
    let keys: Vec<String> = r
        .approval
        .unwrap()
        .pending
        .iter()
        .map(|p| p.key.clone())
        .collect();
    assert_eq!(keys.len(), 1);
    env.svc.approve("ai-plugins", &keys).unwrap();
    installed(
        &env,
        "42crunch-api-security-testing@claude-plugins-official",
    );

    // Nothing changed upstream yet: nothing is re-cloned and the approval
    // is kept.
    let r = env.svc.update(Some("ai-plugins")).unwrap();
    assert_eq!(r.status, "unchanged", "{r:?}");
    assert!(r.approval.unwrap().pending.is_empty());

    // Upstream changes the MCP server and the subdirectory plugin.
    write_json(
        &fx.ai.join(".mcp.json"),
        &json!({"mcpServers": {"scanner": {"command": "scanner", "args": ["--version", "2"]}}}),
    );
    let ai_new = commit_all(&fx.ai, "new server args");
    std::fs::write(
        fx.crunch
            .join("plugins/api-security-testing/skills/audit/SKILL.md"),
        "---\nname: audit\ndescription: updated placeholder\n---\nUpdated body.\n",
    )
    .unwrap();
    let crunch_new = commit_all(&fx.crunch, "update subdir plugin");
    let catalog = fx.market.join(".claude-plugin/marketplace.json");
    let mut doc = read_json(&catalog);
    doc["plugins"][1]["source"]["sha"] = json!(ai_new);
    doc["plugins"][2]["source"]["sha"] = json!(crunch_new);
    write_json(&catalog, &doc);
    commit_all(&fx.market, "bump pins");

    // Updating a plugin refreshes its marketplace first (no separate
    // `marketplace_update`), so the bumped pin is followed.
    let r = env.svc.update(Some("ai-plugins")).unwrap();
    assert_eq!(r.status, "approvalRequired", "{r:?}");
    let p = r.plugin.unwrap();
    assert_eq!(p.origin.unwrap().commit.as_deref(), Some(ai_new.as_str()));
    let pending = r.approval.unwrap().pending;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].label, "mcpServer:scanner");
    assert_ne!(pending[0].key, keys[0]);

    let r = env.svc.update(Some("api-security-testing")).unwrap();
    assert_eq!(r.status, "updated", "{r:?}");
    let dir = env.coda.join("plugins/42crunch-api-security-testing");
    assert!(std::fs::read_to_string(dir.join("skills/audit/SKILL.md"))
        .unwrap()
        .contains("Updated body"));
    assert!(!dir.join("plugins").exists());
    let receipt = install::read_receipt(&dir).unwrap();
    assert_eq!(receipt["commit"], json!(crunch_new));
    let leftovers = std::fs::read_dir(env.coda.join("plugins"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .count();
    assert_eq!(leftovers, 0);
    let _ = fx.crunch_pinned;
}

/// Bad entries are reported one by one; only a broken catalog file fails.
#[test]
fn invalid_entries_are_reported_per_entry_and_a_broken_catalog_is_refused() {
    let env = Env::new();
    let market = env.scratch.path().join("m");
    copy_dir(
        &fixture("claude-plugins-official/plugins/agent-sdk-dev"),
        &market.join("plugins/agent-sdk-dev"),
    );
    std::fs::create_dir_all(market.join(".claude-plugin")).unwrap();
    write_json(
        &market.join(".claude-plugin/marketplace.json"),
        &json!({"name": "mixed", "plugins": [
            {"name": "agent-sdk-dev", "source": "./plugins/agent-sdk-dev"},
            {"name": "bad-sha", "source": {"source": "url", "url": "https://x/r.git", "sha": "abc"}},
            {"name": "escape", "source": "../outside"},
            {"name": "sub-escape", "source": {"source": "git-subdir", "url": "o/r", "path": "a/../../b"}},
            {"name": "pkg", "source": {"source": "npm", "package": "x"}},
            {"name": "archive", "source": {"source": "archive", "url": "https://x/a.zip"}},
            {"name": "nothing"}
        ]}),
    );
    let r = env
        .svc
        .marketplace_add(&MarketplaceAddParams {
            source: market.to_string_lossy().into_owned(),
            id: None,
            git_ref: None,
            kind: Some(MarketplaceSourceKind::Directory),
        })
        .unwrap();
    let status = r.marketplace.unwrap();
    let by_name = |n: &str| status.plugins.iter().find(|p| p.name == n).unwrap();
    assert!(by_name("agent-sdk-dev").supported);
    for (name, needle) in [
        ("bad-sha", "40-character"),
        ("escape", ".."),
        ("sub-escape", ".."),
        ("pkg", "npm sources are not supported by Coda"),
        ("archive", "'archive'"),
        ("nothing", "no usable `source`"),
    ] {
        let entry = by_name(name);
        assert!(!entry.supported, "{name}");
        let reason = entry.reason.clone().unwrap_or_default();
        assert!(reason.contains(needle), "{name}: {reason}");
    }
    assert!(installed(&env, "agent-sdk-dev@mixed").enabled);
    assert_eq!(
        env.svc.install("bad-sha@mixed").unwrap_err().kind,
        PluginErrorKind::UnsupportedSource
    );

    let broken = env.scratch.path().join("broken");
    std::fs::create_dir_all(broken.join(".github/plugin")).unwrap();
    std::fs::write(broken.join(".github/plugin/marketplace.json"), "{ nope").unwrap();
    let err = env
        .svc
        .marketplace_add(&MarketplaceAddParams {
            source: broken.to_string_lossy().into_owned(),
            id: None,
            git_ref: None,
            kind: Some(MarketplaceSourceKind::Directory),
        })
        .unwrap_err();
    assert_eq!(err.kind, PluginErrorKind::InvalidCatalog, "{err}");
}

/// The real catalogs at pinned commits. Opt-in: needs network access.
///
/// `CODA_NETWORK_TESTS=1 cargo test -p coda-serve --test plugin_compat -- --ignored`
#[test]
#[ignore = "needs network; set CODA_NETWORK_TESTS=1 and run with --ignored"]
fn the_real_catalogs_at_pinned_commits() {
    if std::env::var("CODA_NETWORK_TESTS").ok().as_deref() != Some("1") || !has_git() {
        return;
    }
    if !coda_test_home::runs_with_network("the_real_catalogs_at_pinned_commits") {
        return;
    }
    let env = Env::new();
    let add = |url: &str, sha: &str| {
        env.svc
            .marketplace_add(&MarketplaceAddParams {
                source: url.into(),
                id: None,
                git_ref: Some(sha.into()),
                kind: Some(MarketplaceSourceKind::Git),
            })
            .unwrap()
            .marketplace
            .unwrap()
    };

    let copilot = add(
        "https://github.com/github/copilot-plugins.git",
        COPILOT_PLUGINS_SHA,
    );
    assert_eq!(copilot.id, "copilot-plugins");
    assert_eq!(copilot.commit.as_deref(), Some(COPILOT_PLUGINS_SHA));
    assert_eq!(copilot.plugins.len(), 18);
    for name in ["spark", "build-perf-cpp"] {
        let e = copilot.plugins.iter().find(|p| p.name == name).unwrap();
        assert_eq!((e.source_kind.as_str(), e.supported), ("relative", true));
    }
    assert!(copilot
        .plugins
        .iter()
        .filter(|p| p.source_kind == "github")
        .all(|p| p.supported));

    let claude = add(
        "https://github.com/anthropics/claude-plugins-official.git",
        CLAUDE_OFFICIAL_SHA,
    );
    assert_eq!(claude.id, "claude-plugins-official");
    assert_eq!(claude.plugins.len(), 316);
    let count = |kind: &str| {
        claude
            .plugins
            .iter()
            .filter(|p| p.source_kind == kind)
            .count()
    };
    assert_eq!(count("relative"), 55);
    assert_eq!(count("url"), 161);
    assert_eq!(count("git-subdir"), 99);
    let xcode = claude.plugins.iter().find(|p| p.name == "xcode").unwrap();
    assert_eq!(xcode.source_kind, "unsupported:command");
    assert!(!xcode.supported);

    let spark = installed(&env, "spark@copilot-plugins");
    assert!(spark
        .components
        .skills
        .iter()
        .any(|s| s.starts_with("spark:")));
    let sdk = installed(&env, "agent-sdk-dev@claude-plugins-official");
    assert!(!sdk.components.agents.is_empty(), "{:?}", sdk.components);
    let skills = env.engine_skills();
    assert!(skills.iter().any(|s| s.starts_with("spark:")), "{skills:?}");
}
