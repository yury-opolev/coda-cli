# Unified plugin and marketplace management — design

Status: approved (autonomous run, decisions recorded below)
Request: "REQUEST CODA plugins" (2026-12-07)

## Problem

Coda 0.1.198 can register Git/local marketplaces and install plugins only through the
standalone `coda plugin …` CLI. The TUI either refuses (`/plugin install`), writes a settings
shape the engine never reads (`/marketplace add` → top-level `marketplaces.<name> = "<src>"`),
or edits files on its own (`plugin-state.json`, `git pull` in the plugins browser). Serve-mode
clients and the assistant have no supported way to install anything, and catalog entries with
remote Git sources are rejected.

## Decisions (brainstorming answered autonomously)

| Question | Decision |
| --- | --- |
| Where does the authority live? | A host-owned `PluginService` in `coda-serve::plugins::service`. It is the only code that writes plugin settings, approvals, clones and receipts. CLI, serve RPC handlers, the assistant tool and (via RPC) the TUI all call it. |
| Method namespace | Existing `plugins/list` (the running engine's loaded set) is kept. New: `plugins/inventory`, `plugins/install`, `plugins/enable`, `plugins/disable`, `plugins/update`, `plugins/remove`, `plugins/approve`, `marketplaces/list`, `marketplaces/add`, `marketplaces/update`, `marketplaces/remove`. |
| Approval model | Never implicit. Every mutating result carries `approval` (state + pending components with their approval keys). Default `approval: "none"` returns `status: "approvalRequired"` — an explicit result. `approval: "prompt"` uses the existing reverse-request exchange (`request/question`, options Approve/Deny), so `session/getPendingRequests`, `session/resolveRequest` and `session/cancelRequest` apply. Approve → `approved`; Deny/other answer or dismissal → `denied`; cancel/disconnect/timeout → `cancelled`. `plugins/approve` with `decision: "approve"` requires the exact `keys` the client was shown, so a definition that changed in between is never approved unseen. |
| Assistant | A `plugin_manage` tool (not read-only ⇒ normal permission gate for mutations) plus a read-only `plugin_inventory` tool. The assistant can never approve executable components; it gets `approvalRequired` and is told how the user approves. System-prompt guidance distinguishes clone / read skill / install+enable / approve / load. |
| Host authorization | Mutations are refused (JSON-RPC `-32001`, `data.kind = "notAuthorized"`) when the host's user settings say `plugins.management = "disabled"` or the engine runs with `CODA_PLUGIN_MANAGEMENT=disabled`. Hosts without a plugin home (tests, embedders) report `-32601`-style `unsupported`. Changes only ever touch the engine host's `CODA_HOME`. |
| Reload | No hot reload. Results carry `reload { required, reason }` and inventory items carry `loaded` / `requiresNewEngine` computed against the engine's startup set. TUI: `/plugin reload` restarts the engine on the *same saved session* through the existing `/resume` machinery (explicit, refuses while a turn runs, conversation preserved). Serve clients: `session/prepareRestart` + `initialize { restore }`, or a new engine with the session id. |
| Settings | One schema under `plugins` in the host user `settings.json`: `enabled`, `paths`, `marketplaces.<id> {source: directory|git, path, url, ref}`, `management`. Legacy top-level `marketplaces.<name> = "<source>"` and `plugin-state.json` lists are read by discovery (compat) and *migrated* by the service before any write (`migrated` reported in results). Unrelated settings are preserved by the existing locked delta writer (`settings_store::save_changes`). Unmigratable legacy entries (HTTP JSON catalog URLs) stay where they are and are reported. |
| TUI | `/plugin` and `/marketplace` and the plugins browser call the RPCs; the TUI's `Settings::add_marketplace`, `remove_marketplace`, `PluginState` writer and `update_plugin` `git pull` are deleted. Works identically for local and API-only (remote) engines because nothing is written client-side. |
| Catalog sources | Relative strings (`./plugins/x`), `{source:"github", repo, ref?, sha?, path?}`, `{source:"url", url, ref?, sha?, path?}`, `{source:"git-subdir", url, path, ref?, sha?}` and `{source:"git", url, …}`. Remote entries are cloned (shallow, `GIT_TERMINAL_PROMPT=0`) into `~/.coda/plugins/<name>` with a receipt recording marketplace, entry source, url, ref, path, commit and content hash. `npm`, `pip` and anything else are rejected by name. Catalog files are found at `.claude-plugin/marketplace.json` or `.github/plugin/marketplace.json`; plugin manifests at `.claude-plugin/plugin.json`, `.github/plugin/plugin.json` or `plugin.json`. |
| Unsupported features | Unknown manifest keys that name components (e.g. `outputStyles`, `dependencies`, `userConfig`) and catalog entries with `strict: false` and no plugin.json are reported in `unsupported`, never silently dropped. |
| Defaults | No bundled marketplaces; well-known catalogs get no implicit trust. |

## Architecture

```
coda plugin … (clap)  ─┐
serve RPC handlers  ───┼──► PluginService (coda-serve::plugins::service)
assistant tools  ──────┘        │  settings (locked delta) · migration · discovery
TUI /plugin /marketplace ─RPC─► │  git (clone/fetch, no prompts) · receipts · trust store
                                └─► results: typed DTOs in coda-proto::plugins
```

* `PluginService { coda_dir, settings_path, workspace, loaded: Option<Arc<PluginSet>> }` —
  synchronous; async callers use `spawn_blocking`. Returns `Result<T, PluginError>` where
  `PluginError { kind, message }` maps 1:1 to JSON-RPC errors with `data.kind`.
* `coda-proto::plugins` holds the wire DTOs (params/results), schema-registered.
* The CLI keeps its UX (tables, `--yes`, stdin confirm) but is a thin adapter: confirm is a CLI
  concern; the service only records approvals it is given keys for.

## Error kinds

`invalidParams`, `unknownPlugin`, `unknownMarketplace`, `invalidCatalog`, `unsupportedSource`,
`git` (clone/fetch/auth failures, stderr included, credentials never prompted), `conflict`
(already installed / exists), `notAuthorized`, `io`, `approvalChanged` (keys no longer match).

## Testing

* Service unit tests with temp `CODA_HOME`s and temp Git repos (`file://` URLs; offline).
* Settings migration/interop tests (legacy shapes, unrelated keys preserved, CLI ⇄ service ⇄ RPC
  see the same state).
* Host-level RPC tests through `dispatch` (approval none/prompt approve/deny/cancel/disconnect,
  not-authorized, error kinds, no stdout noise).
* TUI tests: `/marketplace add` + `/plugin install` through the App harness against a fake engine
  that forwards to a real `PluginService`; API-only mode leaves client files untouched.
* Engine contract test (real `coda serve` with isolated `CODA_HOME`): headless install of the
  same fixture, then a *second* engine lists the plugin and its skill via `skills/list`.
* Pinned compatibility fixtures: vendored minimal copies of real layouts
  (`anthropics/claude-code` plugins marketplace, a GitHub-source entry) plus an opt-in
  network test (`CODA_NETWORK_TESTS=1`, `#[ignore]`) against pinned commits.
