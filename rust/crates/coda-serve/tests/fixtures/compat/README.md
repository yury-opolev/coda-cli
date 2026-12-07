# Plugin ecosystem compatibility fixtures

Small structural copies of real plugin marketplaces, used by
`tests/plugin_compat.rs`. Each test copies a fixture into a temporary
directory, turns it into a git repository and drives it through
`PluginService` (marketplace add, list, install, update) and discovery.

Only the *structure* is copied: catalog shapes, entry source types, names,
pinned commits, manifest layouts and hook-file formats. Every description,
skill, agent and command body is a placeholder written for these tests; no
upstream prose is included.

## `claude-plugins-official/`

* Upstream: <https://github.com/anthropics/claude-plugins-official>
* Pinned commit: `99f40fddc9a3945daac1137a3298822f86c09861`
* Upstream catalog at that commit: 316 entries (55 relative, 161 `url`,
  99 `git-subdir`, 1 `command`).
* Kept (trimmed to 4 entries, sources and pins unchanged):
  * `agent-sdk-dev`: relative `./plugins/agent-sdk-dev`, with
    `.claude-plugin/plugin.json` (version `1.0.1`), one agent and one command.
  * `ai-plugins`: `{"source":"url", "url", "sha"}`.
  * `42crunch-api-security-testing`: `{"source":"git-subdir", "url", "path",
    "ref", "sha"}`.
  * `xcode`: `{"source":"command", …}`, which Coda must report as unsupported.
* The tests rewrite the `url` and `git-subdir` entries to point at local
  repositories built from `remote-repos/` (and their `sha` to the local
  commits), so no network is needed.

## `copilot-plugins/`

* Upstream: <https://github.com/github/copilot-plugins>
* Pinned commit: `b0216dbc8f6f7ac1cfce85e925dfa5d5e423876a`
* Upstream catalog at that commit: 18 entries at
  `.github/plugin/marketplace.json` (2 relative, 16 `github`).
* Kept (trimmed to 3 entries):
  * `spark`: relative, **no plugin.json**; the catalog entry is the manifest
    (`"skills": ["./skills/spark"]`, a path that does not exist upstream);
    the real skill lives at `skills/spark-app-template/SKILL.md`.
  * `build-perf-cpp`: relative, root `plugin.json` with `"skills":
    ["skills/"]` and `"hooks": "hooks/hooks.json"` in the Copilot CLI hook
    format (`{"version": 1, "hooks": {"sessionStart": [{"type": "command",
    "powershell": …}]}}`), which Coda must report as unsupported.
  * `workiq`: `{"source":"github", "repo":"microsoft/work-iq",
    "path":"plugins/workiq"}`; the tests rewrite it to a local `url` source
    with the same `path`.

## `remote-repos/`

Stand-ins for the repositories remote entries point at (not upstream
copies):

* `ai-plugins/`: a plugin at the repository root with a skill and an MCP
  server (`.mcp.json`), for the `url` + `sha` entry and the update test.
* `claude-plugins-42crunch/`: a repository with
  `plugins/api-security-testing/` (the `git-subdir` target) and a sibling
  `plugins/other/` that must not be installed.
* `work-iq/`: `plugins/workiq/` using the `.github/plugin/plugin.json`
  layout.

The opt-in network test (`CODA_NETWORK_TESTS=1 cargo test -p coda-serve
--test plugin_compat -- --ignored`) checks the real catalogs at the pinned
commits.
