# Skills and plugins reference

Skills are single Markdown files that package a reusable prompt with optional argument, tool,
model, and routing metadata. Plugins bundle skills, commands, agents, MCP servers, LSP servers and
hooks under one manifest so they can be installed, versioned, and trusted as a unit.

This document is the authoring reference for both. It covers the on-disk formats, discovery and
precedence rules, the trust model, the `/skills`, `/plugin`, and `/marketplace` commands, the
serve-protocol surface, and worked examples.

---

## Contents

- [Skills](#skills)
  - [File layout](#file-layout)
  - [Frontmatter reference](#frontmatter-reference)
  - [Argument substitution](#argument-substitution)
  - [Discovery and precedence](#discovery-and-precedence)
  - [Foreign skill sources](#foreign-skill-sources)
- [Plugins](#plugins)
  - [Discovery](#discovery)
  - [Settings](#settings)
  - [Manifest reference](#manifest-reference)
  - [Components](#components)
  - [The model's view](#the-models-view)
  - [Variable interpolation](#variable-interpolation)
- [Marketplaces](#marketplaces)
- [Trust model](#trust-model)
- [Compatibility](#compatibility)
- [Installing from instructions written for Claude Code or Copilot CLI](#installing-from-instructions-written-for-claude-code-or-copilot-cli)
- [Commands](#commands)
  - [`/skills`](#skills-command)
  - [`/plugin`](#plugin-command)
  - [`coda plugin`](#coda-plugin-cli)
  - [`/marketplace`](#marketplace-command)
  - [Interactive browsers](#interactive-browsers)
- [Serve protocol](#serve-protocol)
- [Worked examples](#worked-examples)

---

## Skills

### File layout

A skill is a `SKILL.md` file with a YAML frontmatter block followed by the prompt body:

```markdown
---
name: summarize-diff
description: Summarize a git diff into a changelog entry.
argument-hint: <base-ref> [head-ref]
arguments: [base, head]
---
Read the diff between $base and $head and produce a single changelog line.
```

The skill's directory name and the `name` field should match. The body is the prompt that runs
when the skill is invoked; it is sent verbatim after argument substitution.

### Frontmatter reference

All keys are optional except `name` and `description`. Unrecognised keys are preserved (so a
skill authored for a newer Coda version or another harness still loads) and surfaced under
"unknown fields" in `/skills info`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | string | — | Kebab-case identifier. **Required.** Must match the directory name. |
| `description` | string | — | One-line summary shown in listings and advertised to the model. **Required.** |
| `when-to-use` | string | none | Extra routing text appended to `description` when the skill is advertised to the model. |
| `argument-hint` | string | none | Completion hint shown in `/skills` listings, e.g. `<filename> [options]`. |
| `arguments` | list | empty | Named positional arguments for `$name` substitution in the body. |
| `disable-model-invocation` | bool | `false` | When `true`, the skill is hidden from the model-facing `skill` tool but still runnable via `/skill <name>`. |
| `user-invocable` | bool | `true` | When `false`, the skill is model-only: absent from `/skills` and rejected by `/skill <name>`, but present in the `skill` tool. |
| `allowed-tools` | list | empty | Tools pre-approved for the invoking turn (skips the permission prompt). Never widens a hook-imposed denial. |
| `disallowed-tools` | list | empty | Tools removed from the pool for the invoking turn. Unioned with hook denial lists. |
| `model` | string | inherit | Model override for the turn. `inherit` is normalised to "use the session default". |
| `effort` | string | inherit | Reasoning-effort override for the turn. `inherit` uses the session default. |
| `context` | string | `inline` | Execution mode: `inline` runs the body in the current turn; `fork` runs it in a forked subagent. |
| `agent` | string | general-purpose | Subagent type used when `context: fork`. |
| `paths` | list | empty | Glob patterns restricting which workspaces the skill is advertised to the model in. User invocation via `/skill` is never filtered. |

> `disable-model-invocation` and `user-invocable` are frontmatter-driven, not runtime toggles.
> `/skills enable` and `/skills disable` edit the `disable-model-invocation` flag in place; there
> is no separate on/off state store for skills.

### Argument substitution

The body supports positional substitution before it is sent:

| Form | Expands to |
| --- | --- |
| `$$` | A literal `$`. |
| `$ARGUMENTS` | All supplied values joined with a single space. |
| `$1`, `$2`, … | The nth positional argument (empty string when absent). |
| `$name` | The argument declared under `arguments` with that name. |

Unrecognised `$identifier` forms expand to an empty string; a bare `$` not followed by
an identifier character is kept literally. Substitution runs only when at least one argument
is supplied or the skill declares named `arguments` in its frontmatter — so literal dollar
signs in skill bodies (e.g. `$100`) are preserved when the skill takes no arguments.

> **Note:** `${N:-default}` brace-and-fallback syntax is not currently supported. Use an
> explicit `$name` declaration with a default in the body, or guard the reference with an
> `$ARGUMENTS` check in a shell snippet.

### Discovery and precedence

Skills are discovered from several layers. When two layers define a skill with the same name, the
higher-precedence layer wins. Ascending precedence (later overrides earlier):

| Precedence | Origin | Location | Writable |
| --- | --- | --- | --- |
| 1 (lowest) | `Foreign` | Foreign-ecosystem paths (see below) | Read-only |
| 2 | `Claude` | `~/.claude/skills/` | Read-only |
| 3 | `User` | `~/.coda/skills/` | Yes |
| 4 | `Plugin` | A plugin's bundled `skills/` directory | Via the plugin |
| 5 (highest) | `Project` | `<project>/.coda/skills/` | Yes |

So a project skill shadows a user skill of the same name, which shadows a foreign skill. `/skills
info <name>` reports the winning origin and source path.

### Foreign skill sources

To interoperate with other harnesses, Coda also reads (read-only, lowest precedence):

- `<project>/.agents/skills/` — project-level foreign skills.
- `~/.claude/agents/` — Claude subagent definitions, read as skills.
- `~/.claude/commands/` — Claude command definitions, read as skills.

Foreign skills load with `SkillOrigin.Foreign` and are always overridable by a Coda-native skill
of the same name. The Claude base directory is overridable with the `CODA_CLAUDE_SKILLS_DIR`
environment variable (its parent is used to locate `agents/` and `commands/`); the user directory
is overridable with `CODA_USER_SKILLS_DIR`.

---

## Plugins

A plugin is a directory in the Claude plugin format: a manifest at `.claude-plugin/plugin.json`
(GitHub Copilot CLI's `.github/plugin/plugin.json` and a root `plugin.json` are accepted too, in
that order) plus component folders. The same directory works in other
Claude-format CLIs and in Coda, and it is **read in place** — nothing is copied, so a skill can
reference sibling files by relative path and a local checkout can be edited and tested directly.

```
deep-review/
  .claude-plugin/plugin.json
  skills/review/SKILL.md
  skills/extreme-review/SKILL.md      # may read ../review/SKILL.md
  agents/advocate.md  agents/skeptic.md  agents/architect.md
  commands/*.md                       # optional, loaded like skills
  hooks/hooks.json                    # optional, needs approval
  .mcp.json                           # optional, needs approval
```

### Discovery

Plugins are discovered once per engine instance (no hot reload: start a new session to apply
changes), in this order — a later plugin with the same name replaces an earlier one, and the
replacement is reported in `plugins/list` `notes`:

1. **User:** `~/.coda/plugins/<dir>/` (honours `CODA_HOME`). Git installs — direct and from
   remote catalogue entries — land here.
2. **Settings paths:** each `plugins.paths` entry is a plugin directory, or a directory whose
   children are plugin directories.
3. **Marketplaces:** each `plugins.marketplaces.<id>` — a local directory (`source: "directory"`)
   or a git repository (`source: "git"`, cloned to `~/.coda/marketplaces/<id>`). The plugins it
   offers in place are the relative `source` entries of its catalogue
   (`.claude-plugin/marketplace.json` or `.github/plugin/marketplace.json`), or every plugin
   under `<path>/plugins/` when there is no catalogue file. Remote entries (`github`, `url`,
   `git-subdir`, `git`) are not loaded from the marketplace: `install <name>@<id>` clones them
   into `~/.coda/plugins/<entry name>` (step 1). See [Marketplaces](#marketplaces).
4. **Project:** `<project>/.coda/plugins/<dir>/` — untrusted, like project skills.

One malformed plugin never hides the others: it is listed with its `errors` and contributes
nothing.

### Settings

Only the **user** settings file (`~/.coda/settings.json`) is read, so a project cannot point Coda
at arbitrary directories. Everything plugin-related lives under one `plugins` key:

```jsonc
"plugins": {
  "enabled": { "deep-review": true, "owasp-pr-review": false },
  "paths": [ "D:/src/my-marketplace/plugins/owasp-pr-review" ],
  "marketplaces": {
    "local-dev": { "source": "directory", "path": "D:/src/my-marketplace" },
    "team":      { "source": "git", "url": "https://github.com/org/plugins.git", "ref": "v2" }
  },
  "management": "enabled"
}
```

| Key | Meaning |
| --- | --- |
| `enabled.<name>` | Explicit on/off for a plugin; always wins. |
| `paths` | Plugin directories (or directories of plugin directories) loaded in place. |
| `marketplaces.<id>` | `source: "directory"` with `path` (read in place), or `source: "git"` with `url` and an optional `ref` (branch or tag; cloned to `~/.coda/marketplaces/<id>`, `path` overrides the clone location). |
| `management` | `"enabled"` (the default when absent) allows plugin changes. **Any other value** — `"disabled"`, `false`, `"off"`, a typo — disables them (fail closed), and so does a settings file that cannot be read. When disabled, every plugin change (install, enable, update, approve, remove, marketplace add/remove/update) is refused with `notAuthorized` and a reason naming the value; discovery is unaffected. The environment variable `CODA_PLUGIN_MANAGEMENT=disabled` has the same effect for one engine or command. |

Enablement: an explicit `enabled` entry wins. Otherwise marketplace plugins are **off** until
enabled (a marketplace is a catalogue — `coda plugin install <name>@<id>` enables one) and every
other source is on. A disabled plugin is listed but contributes no component.

**Legacy shapes and their migration.** Older TUIs wrote two shapes the engine now reads for
compatibility and migrates explicitly:

- top-level `"marketplaces": { "<id>": "<source>" }` — a directory, a git URL (optionally
  `url#ref`) or a GitHub `owner/repo` — becomes `plugins.marketplaces.<id>` (`directory`, or `git`
  with `url`/`ref`; a relative directory is stored as the absolute path it named). An id already
  registered under `plugins.marketplaces` keeps its structured entry and the legacy one is
  dropped. Sources Coda cannot use (for example an HTTP URL to a `marketplace.json`) and invalid
  ids stay where they are and are reported. If `plugins`, `plugins.marketplaces` or
  `plugins.enabled` exists but is not an object, it is never overwritten: that part of the
  migration is skipped and reported.
- `~/.coda/plugin-state.json` `disabledPlugins` / `explicitlyEnabled` become
  `plugins.enabled.<name> = false / true` unless an explicit entry exists; the two lists are then
  removed from that file (other keys are kept).

The migration runs before the first plugin change (any `coda plugin` command that writes), touches
only these keys — unrelated settings are preserved by the locked delta writer — and every change is
reported (`Migrated legacy settings: …` on the command line, `migrated` in results). Read-only
commands never write; `coda plugin list` shows what a migration would do as `pending migration`.

### Manifest reference

Only `name` is required; unknown keys are ignored (logged at debug level).

| Field | Type | Meaning |
| --- | --- | --- |
| `name` | string | Plugin name: letters, digits, `-`, `_`, `.`. Prefixes its skills and agents. |
| `version` | string | Shown in listings and stamped on hooks. |
| `description` | string | One-line summary. |
| `author` | string or `{ name }` | Author. |
| `skills` | path or paths | Extra skill directories, **in addition to** `./skills/`. |
| `commands` | path or paths | Extra command directories, in addition to `./commands/`. |
| `agents` | path or paths | Extra agent directories, in addition to `./agents/`. |
| `mcpServers` | object or path | Inline `{ name: server }` map, or a JSON file holding `{ "mcpServers": {…} }` or the bare map. Default: `./.mcp.json` if present. |
| `hooks` | object or path | Claude hooks block (`{ "hooks": { "<Event>": [ … ] } }` or the bare event map), or a path to one. Default: `./hooks/hooks.json` if present. |
| `lspServers` | object, path or array | LSP servers (also `./.lsp.json`). |

Every path must stay inside the plugin directory: absolute paths and `..` escapes are rejected
with a per-plugin error, and the rest of the plugin still loads.

### Components

- **Skills and commands** are listed by `skills/list` as `<plugin>:<name>` with `origin: "plugin"`
  and `plugin: "<plugin>"`, so two plugins shipping `review` never shadow each other. A short
  name resolves by precedence — project > plugin > user > claude > foreign — and when two plugin
  skills share the winning short name the call fails and names both.
- **Agents** (`agents/*.md`, Claude format: `name`, `description`, body = system prompt; Coda's
  `type` key is also accepted, the file stem is the fallback) register as `<plugin>:<agent>`
  subagent types for the `task` tool, whose description lists them. A unique short name
  (`skeptic`) is accepted; an ambiguous one is refused. Built-in types always win. `hooks`,
  `mcpServers`, `permissions` and `permissionMode` keys in an agent file are ignored. An agent's
  `model` is never applied (Claude aliases such as `sonnet` are not provider model ids); `tools`
  is not mapped.
- **MCP servers** start as `plugin_<plugin>_<server>` (tools `mcp__plugin_<plugin>_<server>__*`)
  once approved. A user or project server of the same name wins.
- **Hooks** use the Claude format; `command` handlers are converted into Coda hooks that carry
  their plugin as `plugin_origin` and appear in `hooks/list` with `plugin`. `SessionStart` fires
  once per engine instance, at the first prompt (`source: "startup"`, fail-open); each hook's
  `hookSpecificOutput.additionalContext` is prepended to that prompt. Other events go through
  the same pipeline as user hooks.
- **LSP servers** are merged into the LSP configuration as `plugin:<plugin>:<server>` once approved.

### The model's view

The `skill` tool lists every model-invocable skill (`name: description`) and loads one on demand.
It re-reads the file at call time (edits apply on the next call) and returns:

```
Base directory for this skill: C:\src\deep-review\skills\extreme-review
Plugin: deep-review (root: C:\src\deep-review; also available as ${CLAUDE_PLUGIN_ROOT} / ${CODA_PLUGIN_ROOT})
Subagent types from this plugin (use with the `task` tool's subagentType): deep-review:advocate, …

<skill body>
```

Plugin roots (and the directories of user-level skills) are **readable** by the read-only file
tools (`read_file`, `list_dir`, `glob`, `grep`), so `read_file ../review/SKILL.md` or reading
`scripts/helper.ps1` works without leaving default permission mode. They are never writable by
the write tools: otherwise the model could rewrite a script an approved hook runs. Running a script still goes through the normal `run_command`
permission prompt. The TUI's `/skill <name>` runs local project/user skills directly and hands any
other name (for example `deep-review:review`) to the model's `skill` tool.

The assistant manages plugins with two engine-host tools: read-only `plugin_inventory` (what is
installed, pending, loaded, and what marketplaces offer) and `plugin_manage` (`marketplace_add`,
`marketplace_update`, `marketplace_remove`, `install`, `enable`, `disable`, `update`, `remove`).
`plugin_manage` follows the session permission mode: in the default mode each call asks first,
while auto-accept modes let the assistant register or install plugins without a prompt. Executable
components still require your explicit approval either way, and nothing loads until a new engine.
Relative sources (`./dir`, `../dir`) resolve against the session's working directory, and changes
are refused while the engine is restarting. Requests phrased for Claude Code or Copilot CLI
(`claude plugin marketplace add …`, `/plugin install p@m`, `copilot plugin install …`) map onto
these actions. The assistant can never approve executable components: it reports them pending and
asks you to run `/plugin approve <name>`. Changes load in a new engine (`/plugin reload` or a new
session).

Serve clients approve with `plugins/approve`. With `decision: "prompt"` the engine asks; answering
anything but `Approve`, `session/cancelRequest` or another explicit dismissal reports `denied`,
while a disconnect or timeout reports `cancelled`. Neither records anything.

### Variable interpolation

`${CLAUDE_PLUGIN_ROOT}` and `${CODA_PLUGIN_ROOT}` expand to the plugin directory in skill and
agent bodies and in every string of MCP server, hook and LSP definitions; both are also exported
to the processes those start. `${CLAUDE_SKILL_DIR}` expands to the skill's directory in a skill body.

---

## Marketplaces

A marketplace is a directory (or git repository) that offers plugins. Register one with
`coda plugin marketplace add <id> --path <dir>` (an existing directory, read in place and never
cloned) or `--git <url|owner/repo|local-repo-path> [--ref <ref>]` (always cloned to
`~/.coda/marketplaces/<id>`; a local repository path is cloned from that path), then
enable a plugin from it with `coda plugin install <name>@<id>` (the catalogue entry name or the
plugin's own name). Serve clients pass `kind: "directory" | "git"` the same way; without `kind`
the source's shape decides: absolute, `.`/`..`/`~`-prefixed or `\`-containing sources are
directories, git URLs and `owner/repo` are git, and any other existing directory is a directory.
Ids Coda creates directories for must also avoid a trailing `.` and Windows device names (`CON`,
`NUL`, `COM1`, …).

The catalogue is `.claude-plugin/marketplace.json` (Claude Code) or
`.github/plugin/marketplace.json` (GitHub Copilot CLI); a catalogue file checked out as a git
symlink placeholder (Windows without symlink support) is followed to its target inside the
marketplace. Each `plugins[]` entry is classified on its own, so one bad entry never hides the
others:

- **Relative** (`"./plugins/x"`, `"."`; a bare `"x"` is resolved under `metadata.pluginRoot`) —
  loaded in place from the marketplace; `install <name>@<id>` only enables it. Paths must stay
  inside the marketplace.
- **Git** — `{ "source": "github", "repo": "owner/repo" }`, `{ "source": "url", "url": … }`,
  `{ "source": "git-subdir", "url": …, "path": … }` or `{ "source": "git", "url": … }`, each with
  an optional `ref`, `sha` (a full 40-hex commit; wins over `ref`) and `path` (the plugin's
  directory in the repository). `install <name>@<id>` clones it at that commit into
  `~/.coda/plugins/<entry name>`, keeps only `path` when given, writes the `.coda-plugin.json`
  receipt (including the marketplace, the entry and the pinned commit) and enables it. The
  directory is named after the catalogue entry, but plugins are discovered — and enabled — by
  their manifest name: when the two differ, the plugin is enabled under its manifest name and the
  install result says so, and either name already in use (an existing directory or an installed
  plugin) is a conflict. `update` re-resolves the entry as the catalogue lists it now.

  Which `url`s an entry may use depends on where the catalogue came from. `https://`, `http://`,
  `ssh://`, `git://` and scp-style `user@host:path` are always accepted (and `owner/repo` where
  the source type allows it: `github`'s `repo`, `git-subdir`'s `url`). Local forms — `file://`,
  absolute paths, Windows drive paths and relative paths such as `.` or `../repo` — are accepted
  only from a **local** marketplace (a directory marketplace, or a git marketplace cloned from a
  `file://` URL or a local path); a relative path is resolved against the marketplace root, never
  the engine's working directory. From a remote marketplace such an entry is listed with
  `supported: false` and the reason `a remote catalog may not point at local paths`. Git transport
  helpers (`<transport>::<address>`, e.g. `ext::…`, `fd::…`) and other schemes are always refused.
  A `ref` (here, in a marketplace's settings, in a receipt or as `url#ref`) must be a plausible
  git ref: non-empty, not starting with `-`, without whitespace, control characters, `:` `^` `~`
  `?` `*` `[` `\`, `..` or `@{`, and not ending in `.lock` or `/`. An entry whose name cannot be a
  directory name (`CON`, `name.`, …) is listed as unsupported.
- **Anything else** (`npm`, `pip`, archives, commands, …) is listed with its source kind and
  `supported: false` and refused by `install` with `unsupportedSource`.

When a plugin directory has no `plugin.json`, the catalogue entry itself is its manifest (noted
as `manifest taken from the marketplace entry`). Keys that describe the listing rather than the
plugin (`name`, `source`, `strict`, `category`, `tags`, `displayName`, `featured`, `id`,
`relevance`, `defaultEnabled`, `metadata`, `headers`, `headersHelper`) are not part of that
manifest and are not reported; `dependencies` (not resolved) and `engines` (not checked) are
plugin requirements Coda does not act on, so they are reported as unsupported. When the plugin
has a `plugin.json`, component fields in the entry (`skills`, `mcpServers`, …) are ignored and
reported as unsupported; if the entry also says `"strict": false` (under which Claude Code treats
the overlap as a conflict), that is reported too: `strict:false catalog entry conflicts are not
enforced by Coda; plugin.json is used`.

`coda plugin update`, `/plugin update` and `plugins/update` refresh catalogues before updating
plugins: updating one plugin installed from a git catalogue entry first updates that
marketplace, and updating everything first updates every git marketplace. Only clones under
`~/.coda/marketplaces/` whose `origin` is still the configured URL are fetched; a git entry whose
`path` points elsewhere is a checkout you manage and is never reset. An install already at the
target commit is left alone and reported unchanged (a pinned `sha` is compared directly; a
tracked ref is first resolved with `git ls-remote`, and re-cloned if that fails). Updating
everything continues past a failing marketplace or plugin and reports it. A replaced install is
moved aside and restored if the new one cannot be moved in; on Windows a move that is refused
(`PermissionDenied`) is retried a few times, and if it still fails the error asks you to close
running Coda engines or sessions that use the plugin (their servers may hold files). Leftover
`.old-*` and `.staging-*` directories older than an hour are swept by the next plugin change.
`coda plugin marketplace remove` deletes only a clone Coda made
(`~/.coda/marketplaces/<id>` of a git entry); any other marketplace is just unregistered and its
files are left in place.

Git always runs non-interactively: stdin is closed, terminal and credential-manager prompts are
off, ssh runs with `BatchMode=yes` (unless you set `GIT_SSH_COMMAND`, `GIT_SSH` or git's
`core.sshCommand`), only the `https`, `http`, `ssh`, `git` and `file` transports are allowed
(`protocol.allow=never` with an allow-list and `GIT_PROTOCOL_FROM_USER=0`, so `ext::`, `fd::`
and other transport helpers are refused; `file` is reachable from catalogues only as described
above), URLs are passed after `--`, and a git command running longer than
`CODA_GIT_TIMEOUT_SECS` seconds (default 300) is killed. Private repositories therefore need
credentials that work without a prompt (a credential helper with stored credentials, or an ssh
agent).

A catalogue that exists but is
not valid JSON or has no `plugins` array is refused, as is one that (through a symlink) resolves
to a file outside the marketplace, and a directory with neither a catalogue,
`plugins/<name>/` plugin directories nor a root plugin. A legacy top-level `marketplaces` key
(written by older TUIs) is still read and migrated (see [Settings](#settings)); the TUI's
`/marketplace` command now registers marketplaces through the engine like everything else.

---

## Trust model

Coda never silently runs third-party code:

- **Prompt content** — skills, commands and agents — loads like user skills (project plugins like
  project skills). It cannot execute anything by itself; tools it asks for go through the normal
  permission checks.
- **Executable components** — each MCP server, each LSP server and a plugin's hooks block — need
  **approval**. An approval is keyed by SHA-256 of the plugin manifest bytes plus the component's
  kind, name and definition (and, for project plugins, the plugin directory, binding it to one
  checkout). Any change to the manifest or the definition yields a new key, so it must be
  approved again. The key covers the definition, not the files a command points at, which is why
  plugin directories are read-only to the agent's file tools. Approvals live in
  `~/.coda/plugin-trust.json` under
  `pluginApprovals: { "<hash>": ["mcpServer" | "lspServer" | "hook"] }`.
- The engine never prompts: unapproved components are not started (`plugins/list` reports them in
  `pendingApproval`; their hooks are listed by `hooks/list` disabled and untrusted). Approve with
  `coda plugin approve <name>` (asks y/N on a terminal; `--yes` for scripts); `install` and
  `update` run the same step.
- Hook trust for ordinary project hooks (`hooks/trust`) and skill trust (`skills/trust`) are
  unchanged.

---

## Compatibility

Coda reads the Claude Code plugin format and the GitHub Copilot CLI layout natively. What is
supported (✔), what is reported but not run (✘ reported), and what is not supported (✘):

| Area | Item | Status |
| --- | --- | --- |
| Catalogue location | `.claude-plugin/marketplace.json` | ✔ |
| | `.github/plugin/marketplace.json` | ✔ |
| | Catalogue file that is a git symlink (placeholder file on Windows) | ✔ followed inside the marketplace |
| Plugin manifest | `.claude-plugin/plugin.json` | ✔ (checked first) |
| | `.github/plugin/plugin.json` | ✔ |
| | `plugin.json` at the plugin root | ✔ |
| | No manifest: the catalogue entry is the manifest | ✔ |
| Catalogue entry source | relative (`./plugins/x`, `.`) | ✔ loaded in place |
| | bare name under `metadata.pluginRoot` | ✔ |
| | `github` (`repo`, optional `path`) | ✔ cloned |
| | `url` | ✔ cloned |
| | `git-subdir` (`url`, `path`) | ✔ cloned |
| | `git` (`url`) | ✔ cloned |
| | local `url`s (`file://`, paths) | ✔ from a local marketplace only |
| | `ref` / `sha` pinning | ✔ (`sha` wins) |
| | `strict: false` | ✘ not enforced (`plugin.json` is used; reported) |
| | `npm`, `pip` | ✘ |
| | archives, `command` and other types | ✘ |
| Components | skills | ✔ |
| | commands | ✔ |
| | agents | ✔ |
| | MCP servers | ✔ after approval |
| | LSP servers | ✔ after approval |
| | hooks (Claude format, with or without a `version` key) | ✔ after approval |
| | Copilot CLI hooks (numeric `version` and `powershell`/`bash`/`type: "command"` handlers directly in the event arrays) | ✘ reported |
| | `outputStyles`, `themes`, `userConfig`, `channels`, `dependencies`, `engines` and other unknown manifest keys | ✘ reported as unsupported |
| Variables | `${CLAUDE_PLUGIN_ROOT}`, `${CODA_PLUGIN_ROOT}` | ✔ ([interpolation](#variable-interpolation)) |
| | `${CLAUDE_SKILL_DIR}` (skill bodies) | ✔ |

"Reported" means the plugin is listed with the item under `unsupported` (`plugins/inventory`,
`/plugin list`, `coda plugin list`) and the rest of the plugin still loads.

**Deliberate differences from Claude Code:**

- **No plugin cache.** Git installs live in `~/.coda/plugins/<entry name>` (or
  `~/.coda/plugins/<name>` for a direct git install) with a `.coda-plugin.json`
  receipt; marketplace plugins with relative sources load in place from the marketplace
  directory or clone.
- **No strict-mode merge.** Component fields in a catalogue entry are not merged into an existing
  `plugin.json`; they are ignored and reported, and `strict: false` conflicts are not enforced.
  (Without a `plugin.json` the entry is used as the manifest.)
- **No dependency resolution or engine checks.** `dependencies` and `engines` are reported, not
  acted on.
- **No hot reload** (`/reload-plugins`). Plugins load when an engine starts; use `/plugin reload`
  (TUI) or a new session. `/plugin reload` starts the new engine in the background behind a
  progress box (phase and elapsed time); Esc or Ctrl+C cancels it, stopping the new engine and
  keeping the current one. A timeout (two minutes) or a failed start is reported the same way:
  nothing changes.
- **Settings key.** Enablement lives in `plugins.enabled` in `~/.coda/settings.json`, not
  `enabledPlugins`.
- **No reserved-name enforcement** for marketplace or plugin names.
- **No bundled or default marketplaces**, and no implicit trust for well-known ones: every
  marketplace is registered explicitly and every executable component needs approval.
- **Git never prompts** for credentials (see [Marketplaces](#marketplaces)).

---

## Installing from instructions written for Claude Code or Copilot CLI

| Instruction | Coda (TUI) | Coda (terminal) |
| --- | --- | --- |
| `claude plugin marketplace add owner/repo`, `/plugin marketplace add owner/repo`, `copilot plugin marketplace add owner/repo` | `/marketplace add owner/repo` (or `/plugin marketplace add owner/repo`: `/plugin marketplace …` is routed to `/marketplace …`) | `coda plugin marketplace add <id> --git owner/repo` |
| …with a git URL or a local directory | `/marketplace add <url>` / `/marketplace add <dir>` | `--git <url>` / `--path <dir>` |
| `claude plugin install p@m`, `/plugin install p@m`, `copilot plugin install p@m` | `/plugin install p@m` | `coda plugin install p@m` |
| `copilot plugin install owner/repo` (a repository that is itself a plugin) | `/plugin install https://github.com/owner/repo.git` | `coda plugin install https://github.com/owner/repo.git` |
| `/plugin enable` / `disable` / `uninstall` | `/plugin enable` / `disable` / `remove` | `coda plugin enable` / `disable` / `remove` |
| `/reload-plugins` | `/plugin reload` | start a new session |

A marketplace URL pointing at a raw `marketplace.json` over HTTP is not supported; register the
repository instead. The assistant does the same mapping when asked in a conversation (its
`plugin_manage` tool), so pasting such an instruction into the chat works too.

What each step does — and does not — mean:

1. **Cloning a repository or reading a skill file is not installing.** Reading a `SKILL.md`
   from a checkout only puts its text in the conversation.
2. **Install / enable** registers the plugin on the engine host (`plugins.enabled`, a
   `plugins.paths` entry or a git install under `~/.coda/plugins/`).
3. **Approve.** Executable components (MCP and LSP servers, hooks) stay pending until you approve
   them (`/plugin approve <name>`, `coda plugin approve <name>`, `plugins/approve`). The assistant
   can never approve.
4. **Load.** Nothing changes in the running engine: `/plugin reload` or a new session loads it.
   A plugin is active only when `plugins/inventory` (or `/plugin list`) reports it loaded.

---

## Commands

### `/skills` command {#skills-command}

```
/skills [list | info <name> | enable <name> | disable <name> | reload | validate <path> | new <name>]
```

| Subcommand | Effect |
| --- | --- |
| _(none)_ / `list` | List discovered skills with name, description, and argument hint. |
| `info <name>` | Show origin, source path, argument hint, and flags for a skill. |
| `enable <name>` | Clear `disable-model-invocation` in the skill's frontmatter. |
| `disable <name>` | Set `disable-model-invocation` in the skill's frontmatter. |
| `reload` | Re-scan skill directories and re-register skill-derived slash commands. |
| `validate <path>` | Parse and validate the `SKILL.md` at `<path>` (or `<path>/SKILL.md`). |
| `new <name>` | Scaffold `<cwd>/.coda/skills/<name>/SKILL.md`. |

### `/plugin` command {#plugin-command}

```
/plugin [list | info <name> | install <source> | enable <name> | disable <name>
         | update [<name>] | remove <name> | approve <name> [--yes] | deny <name> | reload
         | marketplace <args>]
```

`/plugin marketplace <args>` is the same as `/marketplace <args>` (Claude Code's spelling).

Every subcommand calls the engine's plugin methods (`plugins/inventory`, `plugins/install`, …), so
the change is made by the **engine host's** plugin service — the same one `coda plugin` uses — and
nothing is written on the machine running the TUI. It therefore works identically for a local
engine and an API-only (remote) one: a remote engine changes its own host's `~/.coda`.

| Subcommand | Effect |
| --- | --- |
| _(none)_ / `list` | Installed plugins on the engine host (`plugins/inventory`): name, version, source, enabled/disabled, trust with the pending component labels, unsupported manifest features and errors. A plugin the running engine has not loaded is marked `installed — not loaded until /plugin reload`; plugins the engine loaded but that are gone on disk are listed too. |
| `info <name>` | Full status: origin (url, ref, commit, marketplace), components, and every pending executable component with its definition. The pending components shown are remembered for `approve --yes`. |
| `install <source>` | `<name>@<marketplace>`, a git URL (`url[#ref]`) or a directory on the engine host. Says it is working first (a clone can take a while). Never prompts: pending executable components are listed with the exact `/plugin approve <name> --yes` to run. |
| `enable <name>` / `disable <name>` | Sets `plugins.enabled.<name>` on the engine host. |
| `update [<name>]` | Refreshes git marketplaces (the plugin's own, or all when no name), then fetches git installs (all when no name); an install already at the target commit is reported unchanged. Components whose approval no longer matches are reported pending again, grouped by plugin. Updating all reports how many plugins failed. |
| `remove <name>` | Removes a git install Coda made, drops a path reference, or disables a marketplace plugin. |
| `approve <name>` | Shows the pending components with their full definitions and remembers them; nothing is approved. |
| `approve <name> --yes` | Approves exactly the keys last shown for that plugin (by `approve <name>`, `info`, or an install/update/enable result) — never a list read afresh. Refused until the components have been shown. If they changed since, the engine refuses (`approvalChanged`) and nothing is approved; review them again. |
| `deny <name>` | Declines the pending components; nothing is recorded and they never run. |
| `reload` | Restarts the engine on this same saved conversation (the `/resume` machinery) so plugin changes load, then reports which plugins the new engine loaded. Refused while a turn is running. A conversation with no messages has never been saved, so there is nothing to restart on: send a message first. |

Each result says what happened (for example `Installed alpha 1.2.3 from marketplace m.`), any
warnings and migrated legacy settings, and — when a new engine is needed — `Run /plugin reload to
start a new engine on this conversation.` Nothing is ever reloaded automatically. Engine refusals
are shown as errors with the message and the error kind (for example `[unknownPlugin]`,
`[notAuthorized]` when `plugins.management` is disabled on the host), and the engine's hint on its
own line. A request the engine does not answer within 600 seconds is not reported as a failure:
it may still complete on the engine host, so check `/plugin list`. Text from the engine and from
plugins (names, descriptions, definitions, messages) is shown with control sequences and
bidirectional overrides removed.

The command line equivalent is `coda plugin`:

### `coda plugin` command line {#coda-plugin-cli}

| Command | Effect |
| --- | --- |
| `coda plugin list [--json]` | Discovered plugins with source, root, state, trust, components, unsupported manifest features and errors (`--json` prints the plugin inventory: `plugins`, `marketplaces`, `errors`, `management`, `migrationsPending`). |
| `coda plugin install <path>` | Adds the directory to `plugins.paths` (loaded in place). |
| `coda plugin install <git-url>[#ref]` | Clones into `~/.coda/plugins/<name>/` (the plugin's manifest name; a `#ref` that is a full 40-hex commit checks out that commit) and writes `.coda-plugin.json` (`source`, `url`, `ref`, `commit`, `installedAt`, `contentHash`). |
| `coda plugin install <name>@<marketplace>` | Enables a relative plugin a registered marketplace offers, or clones a git catalogue entry into `~/.coda/plugins/<entry name>/` (with a receipt) and enables it under its manifest name. |
| `coda plugin enable|disable <name>` | Sets `plugins.enabled.<name>`. |
| `coda plugin update [<name>] [--yes]` | Refreshes git marketplaces (the plugin's own, or all), then fetches git installs to their ref's latest commit (updating the receipt; one already there is left alone), then asks again for any executable component whose approval no longer matches. A `<name>` that is a marketplace id updates that marketplace. |
| `coda plugin remove <name>` | Deletes a git install Coda made (a `~/.coda/plugins/` directory with Coda's git receipt), drops a `plugins.paths` reference, or disables a marketplace plugin. Project plugins and hand-placed `~/.coda/plugins/` directories are never deleted: the error names the directory to delete yourself. |
| `coda plugin approve <name> [--yes]` | Shows and approves pending executable components. |
| `coda plugin marketplace add <id> --path <dir> \| --git <url\|owner/repo\|repo-path> [--ref <ref>]` | Registers a marketplace: `--path` reads an existing directory in place; `--git` always clones (at `--ref` when given). |
| `coda plugin marketplace list \| remove <id> \| update [<id>]` | Lists, unregisters (deleting only a clone Coda made) or fetches marketplaces (only Coda's own clones). |

All commands go through the host's plugin service, edit `~/.coda/settings.json` with locked delta
writes and take effect in the next session. Errors print `coda plugin: <message>` (and a hint) on
stderr and exit with status 1.

### `/marketplace` command {#marketplace-command}

```
/marketplace [list | add <source> [--id <id>] [--ref <ref>] [--path | --git] | update [<id>] | remove <id>]
```

Like `/plugin`, every subcommand is carried out by the engine host (`marketplaces/list`,
`marketplaces/add`, `marketplaces/update`, `marketplaces/remove`); nothing is written locally, so
it works the same for local and remote engines. `list` shows each marketplace's kind, location
and the plugins it offers (with the `/plugin install <name>@<id>` to run). `add` registers a
directory (`--path`, read in place) or a git URL / `owner/repo` (`--git`, cloned on the engine
host); without a flag the source's shape decides. Quote a path that contains spaces. `browse` and
`search` are not available yet; use `/marketplace list`. See [Marketplaces](#marketplaces).

### Interactive browsers

Typing `/skills` or `/plugins` opens an interactive overlay instead of listing to the transcript.
Subcommands (e.g. `/plugin list`, `/plugin info foo`) go through the normal command path.

**Skills browser** (`/skills`):

| Key | Action |
| --- | --- |
| ↑ / ↓ (or `k` / `j`) | Move selection. |
| PgUp / PgDn, Home / End | Jump. |
| Enter | Open the detail view (frontmatter, source path, argument hint). |
| `r` | Reload skills. |
| Esc | Return to the list from detail, then close. |

**Plugins browser** (`/plugins`, the plugins installed on the engine host, from `plugins/inventory`):

| Key | Action |
| --- | --- |
| ↑ / ↓ | Move selection. |
| Enter | Open the detail view (version, source, state, trust, pending components, errors). |
| Space | Enable or disable the selected plugin on the engine host (`plugins/enable` / `plugins/disable`, decided from its installed state). |
| `u` | Update the selected plugin on the engine host (`plugins/update`). |
| Esc | Return to the list from detail, then close. |

Each row shows the installed state (`enabled`/`disabled`) and whether the running engine has it:
`loaded`, `not loaded`, or `needs /plugin reload` when the installed state differs from what the
engine loaded. After a toggle or an update the browser is re-read from the engine host. Both
report the result like `/plugin` and take effect after `/plugin reload`.

---

## Serve protocol

| Method | Result |
| --- | --- |
| `skills/list` | `{ skills: [{ name, description, origin, enabled, userInvocable, sourcePath?, argumentHint?, plugin? }] }` |
| `plugins/list` | `{ plugins: [ { name, version?, description?, source, root, enabled, trusted, trust, isExternal, components: { skills, commands, agents, mcpServers, hooks, lspServers }, pendingApproval, notes, errors } ], errors }` — what this engine loaded at startup |
| `plugins/inventory`, `plugins/install`, `plugins/enable`, `plugins/disable`, `plugins/update`, `plugins/remove`, `plugins/approve`, `marketplaces/list`, `marketplaces/add`, `marketplaces/update`, `marketplaces/remove` | Host-side management through the same service as `coda plugin`; see [Plugin and marketplace management](serve-protocol.md#plugin-and-marketplace-management-rust). |
| `hooks/list` | Plugin hooks carry `plugin`; `trusted` is `false` until approved. |
| `skills/trust` | Refused in an unattended serve session (no interactive callback). |

`source` is `user`, `project`, `path` or `marketplace:<id>`; `trust` is `notRequired`, `approved`,
`partial` or `pending`; `trusted` is `true` when nothing is pending. Components are qualified
names (`deep-review:review`), hook event names, and server names. See
[`docs/serve-protocol.md`](serve-protocol.md) for the wire-level details.

---

## Worked examples

### A user-invocable skill with an argument

`~/.coda/skills/changelog/SKILL.md`:

```markdown
---
name: changelog
description: Turn a diff range into a changelog line.
argument-hint: <base-ref> [head-ref]
arguments: [base, head]
allowed-tools: [shell]
---
Run `git log --oneline $base..$head` and write one changelog bullet summarising the range.
```

Invoke it directly (`user-invocable` defaults to true):

```
/changelog v1.2.0 HEAD
```

### A model-only routing skill

```markdown
---
name: security-triage
description: Assess a code change for security impact.
when-to-use: When the user asks whether a change is safe to merge.
user-invocable: false
model: gpt-5
effort: high
---
Review the pending change and report exploitable risks with severity and confidence.
```

This skill never appears in `/skills` and cannot be run with `/skill`, but the model may route to it
via the `skill` tool.

### Loading two review plugins from a local checkout

```jsonc
// ~/.coda/settings.json
"plugins": {
  "paths": [ "D:/src/reviews/plugins/deep-review", "D:/src/reviews/plugins/owasp-pr-review" ]
}
```

A new session lists both in `plugins/list`; `deep-review:review` can start the
`deep-review:advocate`, `deep-review:skeptic` and `deep-review:architect` agents in parallel, and
the OWASP skill reads `../teams-owasp-pr-review-monitor/reviewer-contract.md` from the plugin
directory. Editing a file under `D:/src/reviews` takes effect in the next session (skill bodies
are even re-read on each `skill` call); `coda plugin disable deep-review` removes all of its
components from the next session.
