# Rust serve API catalog

This catalog describes the Rust `coda serve` / `coda-engine serve` contract,
not the retired C# socket host. The wire protocol version remains `1`; the
additive state contract is `2026-09-1`. Read `initialize.capabilities` rather
than inferring support from a product version or a method name.

## Ownership and transport

The engine executes work and owns sessions, history, permissions, provider
configuration and tool connections on its host. Its caller owns the process
and one bidirectional, Content-Length-framed JSON-RPC connection over stdio.
Keep stdout exclusively for protocol frames; diagnostics use stderr/files.

An external application may own that connection for the lifetime of a VM
worker and multiplex browser users itself. Coda does not implement a relay,
network listener, multi-client attachment, durable event journal, control
leases or remote-user authentication. `--api-key` is an LLM credential, not
a password for control clients. Closing the engine's stdin is not detach.

The normal TUI launches its engine automatically and uses this same public
API. A custom `--engine` or `CODA_ENGINE` is API-only: a client must not treat
its own settings files or credential store as that engine's configuration.
Default local launch can explicitly authorize local maintenance. An engine
cannot grant that authority by claiming it is local.

## Request inventory

**Reusable** means a routed operation with real behavior. **Limited** means
the route exists but does not provide the richer behavior an orchestrator
might infer from its name. Unsupported operations are listed separately.

| Method | Class | Contract / limitation |
|---|---|---|
| `initialize` | Reusable | Negotiate the connection, optionally resume a validated saved session; returns session/engine identity, capabilities and baseline event cursor. With `restore` (`true` / `"suspended"`, or the `coda serve --restore` default) it also applies the restart file a previous engine wrote with `session/prepareRestart` and reports it in `restored`; a newer file format is `-32017` with no side effects. A session that another engine has active is `-32018` (`data`: `schemas/SessionInUseData.json`). With `fork` it opens a copy, and the original is only read. Clients initialize before running work. |
| `shutdown` | Reusable | Stop this engine; not a user/browser detach operation. |
| `session/prompt` | Reusable | Run one foreground turn; response arrives when execution ends. A concurrent prompt is refused, not queued. Optional `sender` (`{ handle, title?, isSession, approvalsOff? }`) says that another agent wrote the text. |
| `session/interrupt` | Reusable | Request cancellation of the active turn. Observe terminal state; a request acknowledgement alone is not completion. |
| `session/steer` | Reusable | Add text — and, with capability `steering.images`, optional `images` (same shape and validation as `session/prompt`) — to the active turn's inbox as one message; returns a message ID or a rejection reason (`noActiveTurn`, `turnEnding`, `emptyText` = neither text nor images, `invalidImage`, `imagesUnsupported`, `attachmentCapacity`, with optional `rejectedDetail`). Queued images are bounded to 32 MiB of base64 in aggregate. A refusal queues nothing. No future-job backlog. Optional `sender` as for `session/prompt`. |
| `session/recallSteering` | Reusable | Atomically withdraw the person's pending inbox messages, each with its `images`. Texts with a `sender` stay queued; `{ ofOthers: true }` withdraws those instead. Destructive; never use for queue inspection. Queue status (`steering.pending[].images`) carries image metadata only. |
| `session/getState` | Reusable | Authoritative snapshot with identity, cursor, lifecycle (`initializing`, `ready`, `busy`, `draining`, `stopping`, `stopped`), phase, queue, tools, requests, configuration, usage and limits, plus `drain` progress while a planned restart drains. `sections` filtering is unsupported and rejected. |
| `session/getEvents` | Reusable | Bounded replay for a matching engine instance. Ring eviction and process replacement are explicit, not silent success. |
| `session/getHistory` | Reusable | Rich committed history plus optional live projection, with instance/epoch/length fences and bounded pages. |
| `session/listSessions` | Reusable | Bounded saved-session discovery within the engine's workspace. Available before initialize. |
| `session/history` | Limited | Legacy text-only projection. Use `getHistory` for reasoning, images and tool structure. |
| `session/messages` | Limited | Legacy indexed text projection; not a rich-history consistency fence. |
| `session/fork` | Reusable | Branch committed history into a new session; owns the foreground slot and changes the history epoch. |
| `session/rewind` | Reusable | Remove later committed history; owns the foreground slot and changes the history epoch. |
| `session/compact` | Reusable | Compact history with the configured provider; busy while running, with a new history epoch on replacement. |
| `session/import` | Reusable | Import a portable `*.coda-session.json` bundle as a new session in the current workspace; the inverse of export. Never touches the live session, so it neither owns the foreground slot nor changes the history epoch. |
| `session/getPendingRequests` | Reusable | Read outstanding permission/question/plan requests without resolving them. |
| `session/resolveRequest` | Reusable | Resolve an instance-bound request handle exactly once, with kind-specific validated outcome. A stale or consumed handle is an error. |
| `session/cancelRequest` | Reusable | Apply deny / no-answer / reject to one outstanding request. Does not shut down the connection. |
| `session/models` | Reusable | Engine-owned model inventory and current model/provider information where known. Not a frontend settings lookup. |
| `session/setModel` | Reusable | Select the model for subsequent turns; no persistent settings write. |
| `session/setEffort` | Reusable | Validate and set session reasoning effort for subsequent turns. |
| `model/adjustEffort` | Reusable | Adjust a specified model's effort without implicitly activating that model. |
| `model/reasoningCapability` | Reusable | Live authority for supported effort levels, auto/current state and indeterminate capability. Unknown is not unsupported. |
| `model/contextCapability` | Reusable | The active model's context tiers (`unknown`/`single`/`tiered`), requested vs effective tier, effective window and its source, with a cost disclosure for tiered models. Fetches the model list at most once when unknown. |
| `session/setContextTier` | Reusable | Validate and set the session's context tier for the active model (`default`, `long_context`, or `auto` to clear). Unsupported or unconfirmable tiers return `ok: false` with a reason and change nothing. Session-only; clients persist `contextTierByModel` themselves. |
| `session/setPermissionMode` | Reusable | Update the mode read by subsequent permission checks; not a persistent preference. |
| `session/setSystemPrompt` | Reusable | Set/clear the session prompt override for subsequent turns. |
| `session/setSystemContext` | Reusable | Set (`text` string) or remove (`text` null/absent) one keyed host-provided block appended after the system prompt, for the main agent, its steers and its subagents. Params `{ sessionId, key, text, transient }`; result `{ ok, keys }`. A `transient` block is not saved and not forked. Requires initialize; advertised as capability `session.systemContext`; saved with the session. See [serve-protocol](../serve-protocol.md#host-system-context-rust--sessionsystemcontext-capability). |
| `session/setName` | Reusable | Name the session for the person: 1 to 60 characters, without control, direction and invisible characters. Params `{ sessionId, name }`; result `{ ok, name }`. Requires initialize; advertised as capability `session.name`; kept in the session file, and not copied by a fork. See [serve-protocol](../serve-protocol.md#the-name-of-a-session-rust--sessionname-capability). |
| `session/checkSaved` | Reusable | Whether another engine went on with this session: the conversation in the session file is not the one that this engine read or saved last. No params; result `{ changedElsewhere }`. Requires initialize. See [serve-protocol](../serve-protocol.md#one-session-in-one-engine-rust--sessionlock-capability). |
| `session/handOver` | Reusable | Let the engine that replaces this one have the session. No params; result `{ ok, key? }`, and the key goes into `initialize.handOverKey`. Until `session/takeBack` this engine saves nothing and begins no turn. Requires initialize; advertised as capability `session.lock`. See [serve-protocol](../serve-protocol.md#one-session-in-one-engine-rust--sessionlock-capability). |
| `session/takeBack` | Reusable | The other engine did not come: this one goes on with the session, and the key is void. No params; result `{ ok }`. Requires initialize. See [serve-protocol](../serve-protocol.md#one-session-in-one-engine-rust--sessionlock-capability). |
| `session/setGoal` | Reusable | Configure the session goal and budgets; not fleet scheduling. |
| `config/describe` | Reusable | Describe ownership, mutability, applicability and safe effective values. Available before initialize. |
| `config/set` | Reusable | Delegate supported session settings to their validated setters. Refuse startup-only, file-owned and client-local settings. |
| `mcp/list` | Reusable | Read-only, secret-free configuration/runtime inventory on the engine host. Available before initialize. |
| `mcp/auth` | Reusable | Sign in to (`login`) or out of (`logout`) an HTTP MCP server on the engine host: browser OAuth for `oauth`, the Windows account broker for `entra-broker`. A failed action is `ok: false` with a message; messages are sanitised like `mcp/list` errors; an engine without MCP returns an error. Requires initialize. |
| `mcp/attach` | Reusable | Give the running engine the tools of one stdio server of the client, or take them away (no `server`). There is one at a time. It is in no `.mcp.json` and not in `mcp/list`, and it goes with the engine. A server that does not start is `ok: false` with the reason, and then none is attached. A server that dies is started again. With `isBridge: true` it is push-messenger's bridge, and `list_sessions` and some `send_message` calls need no approval (see `serve-protocol.md`, "Messages between sessions"). |
| `session/scheduleList` | Reusable | List this engine's scheduled-task definitions; not fleet inventory. Reports live `state`, `runsStarted`, configured bounds and any retirement reason. |
| `session/scheduleCreate` | Reusable | Create a scheduled-task definition in the engine's scope. Accepts the optional `maxRuns` / `expiresAt` / `expiresIn` bounds only when `schedules.bounds` is advertised. |
| `session/scheduleDelete` | Reusable | Delete a scheduled-task definition in the engine's scope. Stops future runs; does not interrupt a run already executing. |
| `hooks/list` | Reusable | List hook configuration with engine-side trust information. |
| `hooks/info` | Reusable | Describe a hook selected by the method's parameters. |
| `hooks/trust` | Reusable | Apply the engine's hook trust operation; caller authorization must be supplied by the external control plane. |
| `skills/list` | Reusable | Discover skills on the engine host. |
| `skills/trust` | Unsupported | Always refused in serve mode. |
| `plugins/list` | Reusable | Plugins this engine loaded at startup: name, version, source, root, enabled, trust state, contributed components, pending approvals and per-plugin errors (see [skills-and-plugins](../skills-and-plugins.md#serve-protocol)). Host-installed state that may need a new engine is `plugins/inventory`. |
| `plugins/inventory` | Reusable | Everything installed and registered on the engine host, with `loaded` / `requiresNewEngine` against this engine's startup set, the management policy and pending legacy migrations. Never writes. Available before initialize. |
| `plugins/install`, `plugins/enable`, `plugins/disable`, `plugins/update`, `plugins/remove` | Reusable | Change the engine host's plugins (a directory registered in place, a git URL, or `name@marketplace`). Results are `PluginOpResult` with `approval` and `reload`; executable components are never approved implicitly (`approval: "prompt"` asks through `request/question`). Changes apply to new engine instances. Refused with `-32016` while draining. Available before initialize. See [Plugin and marketplace management](../serve-protocol.md#plugin-and-marketplace-management-rust). |
| `plugins/approve` | Reusable | Approve exactly the pending component `keys` the user was shown, deny, or prompt the user. A changed definition is `approvalChanged` and records nothing. |
| `marketplaces/list`, `marketplaces/add`, `marketplaces/update`, `marketplaces/remove` | Reusable | Register directory (in place) or git marketplaces (`.claude-plugin/marketplace.json` or `.github/plugin/marketplace.json`) on the engine host. Available before initialize. |
| `session/pendingMessages` | Reusable | Non-destructive recovery of engine-owned background notifications (`notify_user`, Stage 2). Available before initialize; see [Background notifications](#background-notifications-notify_user). |
| `session/backgroundAll`, `task/background` | Reusable | Stop *waiting* on foreground tasks (all, or one); the work keeps running and reports later. Requires initialize. |
| `session/stopAllTasks`, `task/stop` | Reusable | Stop running tasks and their process trees. Requires initialize. |
| `task/send` | Reusable | Deliver a message to a running subagent's inbox. Requires initialize. |
| `task/suspend`, `session/suspendAllTasks` | Reusable | Pause one subagent (with its descendants), or every subagent, at the next safe point; status becomes `suspended` and `event/taskSuspended` is published. Other task kinds are `notSuspendable`. Requires initialize. See [Task suspension](../serve-protocol.md#task-suspension-rust). |
| `task/resume`, `session/resumeAllTasks` | Reusable | Clear one subagent's, or every, explicit suspension; `event/taskResumed` follows. Refused with `-32016` while draining. Requires initialize. |
| `session/askAside` | Reusable | A side question answered by one tool-less model request over the conversation and the live task table; never added to history, works during a turn. Requires initialize. |
| `session/prepareRestart` | Reusable | Planned restart: enter the `draining` lifecycle (new work refused with `-32016` "restart pending"), wait up to `drainTimeoutMs` for work to finish or subagents to suspend, interrupt the rest, and write the owner-only restart file the next engine's `initialize { restore }` applies once. The engine stays draining. Requires initialize. See [Planned restart](../serve-protocol.md#planned-restart-rust). |

The new `session/getHistory`, `session/getPendingRequests`,
`session/resolveRequest`, `session/cancelRequest` and `config/set` methods
require completed initialization. Read-only discovery does not. Legacy
routes retain their compatibility parsing; new query routes reject malformed
recognized fields instead of silently dropping fences. Unknown additive
fields are tolerated.

Plugin and marketplace errors carry `data: { kind, hint? }`
(`schemas/PluginErrorData.json`): `notAuthorized` is `-32001`,
`invalidParams` is `-32602`, every other kind is `-32000`. An engine without a
plugin home answers those methods with `data.kind: "unsupported"`.

Engine-specific JSON-RPC error codes: `-32002` (session not found),
`-32010` (engine instance changed),
`-32011` (not initialized), `-32012` (stale history epoch), `-32013` (history
length moved), `-32014` (unknown or already resolved request), `-32015`
(outcome does not match the request kind), `-32016` (`restart pending`: the
engine is draining for a planned restart), `-32017` (the restart file's
format is newer than this engine supports; `initialize` changed nothing) and
`-32018` (another engine has the session active; `initialize` changed nothing).

Initialization shares the foreground exclusion slot with prompts and history
mutations. A concurrent initialize or an initialize during an active operation
is refused before it changes capabilities, session history or credentials.
Idle repeated initialization remains supported for compatibility. While an
accepted handshake is running the lifecycle is `initializing`, not a
synthetic model turn; readiness is published only after the slot is released.
Stopping/stopped engines refuse initialization.
An in-flight handshake cannot subsequently complete successfully after
shutdown. `session/interrupt` refuses a handshake rather than arming
cancellation of a future prompt; use `shutdown` to stop the engine.
Use the `initialized` flag, not lifecycle `ready`, to determine whether the
handshake completed: legacy prompt calls may run without initialization.

An accepted handshake is not a rollback transaction. A resume or provider
change already applied before a later startup failure can remain applied,
and capability negotiation is one-way for the connection. After such an
error, re-read authoritative state before retrying, or replace the engine.

## Events and reverse requests

Every engine event has an instance-scoped `seq`. New state event methods are
sent only when `clientCapabilities.stateEvents` is true. Legacy event methods
remain available with additive metadata; unnegotiated state events can leave
holes in a legacy client's received sequence. Replay sequence allocation is
independent of negotiation.

`clientCapabilities.maxEventPayloadBytes` is reserved; it does not impose an
outgoing frame-size limit. `events.payloadLimitNegotiation` is explicitly
unsupported. The snapshot's retention/projection limits describe the
actual bounds; do not treat a client preference as an acknowledged limit.

`clientCapabilities.richHistory` is also a reserved reader hint, not a
format switch. `history.rich` reports the rich-history API's availability;
`history.richNegotiation` is unsupported and `session/getHistory` returns
the same structured projection regardless of that hint.

| Event methods | Meaning |
|---|---|
| `event/assistantText`, `event/assistantTextComplete` | Assistant text deltas and completion. |
| `event/thinking`, `event/thinkingComplete` | Provider-confirmed reasoning lifecycle / available summary. Silence is not evidence of reasoning; encrypted reasoning is not exposed. |
| `event/toolCall`, `event/toolProgress`, `event/toolResult` | Tool lifecycle, input/results and timing. Match canonical turn + batch + call IDs; provider IDs alone may repeat. |
| `event/turnComplete`, `event/stop` | Legacy turn termination notifications. Turn completion is distinct from the engine becoming ready for another prompt. |
| `event/usage`, `event/streamProgress` | Reported response usage (uncached `inputTokens` plus additive cache categories and `totalInputTokens`) and streaming progress; do not silently interpret last-response usage as cumulative. |
| `event/error`, `event/limitReached` | Execution errors and enforced limits. |
| `event/notice` | One line for the person that is no error: a deny rule refused a call, a permission rule has a mistake, or a session cannot be locked or was lost. See [Permission rules](../serve-protocol.md#permission-rules-rust). |
| `event/steeringDelivered` | Inbox entries injected at a safe boundary, not proof of provider receipt or execution. |
| `event/taskStarted`, `event/taskOutput`, `event/taskCompleted` | Task lifecycle: one start and one completion per task (kind, title — absent only for legacy restored tasks, owning agent, mode) and throttled, bounded, secret-redacted output (≤ 4 frames/s per task, ≤ 2 000 chars, withheld while the client is not reading). A subagent re-created by a planned-restart restore starts again with `resumed: true`. `session/listTasks` stays authoritative. |
| `event/taskSuspended`, `event/taskResumed` | A subagent paused at a safe point (`reason`: `requested`, `parent` or `restart`; status `suspended`, not finished) and continued. |
| `event/scheduleLifecycle` | Existing background lifecycle vocabulary. Do not infer complete fleet or background counters from availability of this name. |
| `event/promptRewritten`, `event/responseRewritten` | Hook rewrite notifications. |
| `event/toolInputModified`, `event/toolResultModified` | Hook changes to tool content. |
| `event/permissionDecided`, `event/permissionsUpdated` | Permission hook/control notifications. |
| `event/subagentBlocked`, `event/subagentResultModified` | Subagent hook decisions/content changes. |
| `event/compactionCancelled`, `event/postCompactContextInjected` | Compaction hook notifications. |
| `event/compaction` | One compaction attempt finished (automatic, overflow or manual): outcome, reason, sizes, summariser budget and checkpoint file name. Content-free; `message` is a fixed display sentence. See [Compaction diagnostics](../serve-protocol.md#compaction-diagnostics-rust). |
| `event/contextWindow` | The effective context window, its source (`live`, `catalog`, `setting`, `fallback`) and the resolved auto-compaction threshold, sent when they change. Content-free. |
| `event/lifecycle`, `event/activity` | **Gated:** engine availability and foreground activity transitions. |
| `event/turnEnded`, `event/sessionChanged` | **Gated:** authoritative turn outcome and history/session reset fences. |
| `event/configChanged`, `event/steeringQueue` | **Gated:** effective configuration and authoritative queue state/outcomes. |
| `event/requestPending`, `event/requestResolved` | **Gated:** interaction registry changes and actual resolution outcomes. |
| `event/usageUpdated` | **Gated:** the engine's authoritative usage accounting (same shape as the snapshot's `usage`): last-request context measurement and staleness, cumulative totals by category and model, coverage, cost estimate and context window. Assign, never accumulate. |
| `event/eventsDropped` | **Gated:** explicit loss of retained event coverage; obtain an authoritative snapshot/history instead of guessing missing deltas. |
| `event/agentMessage` | A background context (a scheduled run, a subagent, or trusted main) published a passive notification via `notify_user`. See [Background notifications](#background-notifications-notify_user). |
| `event/agentMessageDelivered` | The trusted main conversation's own inbox (`ask_main`) delivered one or more accepted requests into the running turn's live history. Metadata only — see [Main inbox](#main-inbox-ask_main). |
| `event/presentationRecord` | A presentation record (task completion card or passive notification) was accepted or changed. Params are the record itself. See [Presentation timeline](#presentation-timeline). |

`request/permission`, `request/question` and `request/planApproval` are
server-initiated JSON-RPC requests, not notifications. Reply using their RPC
ID, or resolve the canonical `requestId` through the session API. Both paths
share one registry: a second resolution never grants twice. Never answer a
new engine using a previous instance's numeric RPC ID.

`request/question` params include `acceptsImages` (absent means `false`; also in
the pending `display`). The reply, raw or as the `session/resolveRequest`
outcome, is `{ answer, images? }`, where `images` holds at most 8 `WireImage`
values (`image/png`, `image/jpeg`, `image/gif` or `image/webp`, valid base64,
at most 5 MiB each). An invalid raw reply is `noAnswer.malformed`; an invalid
`resolveRequest` outcome is refused for correction. The engine drops images on
an `acceptsImages: false` question. Accepted images follow the tool result in
history and never appear in an event.

Permission requests currently have no `callId`: the permission callback does
not receive the tool-call identity. Use the request's own identity and display
context; do not infer a correlation with a concurrent tool call.

There is no default question answer. Decline, disconnect, timeout or malformed
answer aborts required question handling; it must not choose the first option,
manufacture an empty answer, or authorize a subsequent model request.
Permission and plan failure defaults are deny and reject. Reverse-request
timeouts are off by default. A resolved-event outcome can confirm an external
answer without containing that answer's text; clients must not invent it.

## Reconstructing a view

Take the identity/cursor from initialize or `session/getState`, buffer events
during reads, discard events already covered by the snapshot, and apply later
events in sequence. Detect both explicit loss events and client-observed gaps.
On a gap, replay retained events or re-read authoritative state and history.
On instance replacement, retire old interactions and discard old cursors.

For rich-history paging, carry the returned engine instance, live history
epoch and committed history length as fences. Restart a read on a moved
fence; do not combine pages from different histories. Append the live
projection once, not once per page, and do not treat user-role tool-result
entries as user prompts: use `entryKind`.

A delivered steering message appears in the live projection tagged with `steeringMessageId`,
in the same read that reports its `delivered` outcome. A client that queued it holds the
original text and should match on that id rather than on the text, which is not an identity.

An entry the engine itself injected carries `runtimeOrigin`. Today that is only
`{ "kind": "taskCompletion", "messageId", "taskId", "presentationItemId" }`: the
model-facing report of a finished background task, which is still a `user`/`userPrompt`
entry for clients that ignore the field. Do not render it as an operator prompt; show the
presentation record named by `presentationItemId` instead, keep the entry's index in your
layout bookkeeping, and fall back to a bounded rendering of the entry when that record is
absent. Treat an unknown `kind` as no origin, and never infer an origin from text.

Honor advertised bounds and omission metadata. Missing elapsed time,
credentials resolution, provider identity or background counts means unknown,
not zero or false. Server elapsed durations are authoritative baselines;
clients can advance them with a local monotonic clock without backdating a
local instant using a remote wall clock.

Queue outcomes are bounded. Preserve original editable drafts separately if
recovery is needed; a message missing from both pending and retained outcomes
has an unknown disposition. Never automatically submit it again.

## Bounded schedules

`schedules.bounds` is a capability, not a version check, and clients must read
it before relying on a schedule bound: an engine without it accepts `maxRuns`,
`expiresAt` and `expiresIn` on `session/scheduleCreate` and silently ignores
them, turning "seven runs" into an unbounded schedule with no error. Manage the
limit client-side when it is absent.

When advertised, `session/scheduleCreate` validates bounds with the same code
the engine's `schedule_create` tool uses: `maxRuns` must be an integer in
`1..=4294967295`; `expiresAt` (absolute ISO-8601 with offset) and `expiresIn`
(relative, `30m` / `2h` / `7d`) are mutually exclusive; a deadline at or before
"now" is refused; and a definition whose first occurrence already falls outside
its deadline is refused rather than created dead.

`session/scheduleList` then reports `maxRuns`, `expiresAtUtc`, `runsStarted`,
`retiredReason` and `retiredAtUtc`, plus a derived `state`. Read these
literally:

- `runsStarted` counts **accepted launch attempts**, including runs that later
  failed. Only a launch refused outright, with nothing executed, is uncounted.
- `expiresAtUtc` is **exclusive**: no run starts at or after it. Expiry does not
  interrupt a run already executing.
- `state` is one of `idle`, `running`, `pending`, `retiring`, `completed`,
  `expired`, `cancelled`, `failed`. **`retiring` means work is still in
  flight** for a schedule that will not start another run — it is not a
  finished schedule, and `completed` specifically means the run budget was
  spent, not that the last run succeeded. The last run's own outcome remains a
  separate field (`lastOutcome`).
- Absent bound fields mean *unlimited*, never zero.

Schedules are engine-scoped and **in memory only** in the Rust engine: no
schedule state is written to disk on its own, and an engine that simply exits
or crashes loses them. Do not build resumption on top of
`session/scheduleList`. A **planned** restart does carry them over:
`session/prepareRestart` saves every definition (id, bounds, `runsStarted`,
next run) in the restart file and `initialize { restore }` re-creates them,
moving a recurring slot missed during the restart to the next one (no catch-up
burst) — see [Planned restart](../serve-protocol.md#planned-restart-rust).

## Presentation timeline

`presentationTimeline` (see `initialize.capabilities`; `version` is the record
schema version, currently `1`) means the engine owns the user-visible records
that are not part of the model conversation: main-agent background task
completions (`taskCompletion`) and passive `notify_user` notifications
(`notification`). Each record has a stable `itemId`
(`task:<engineInstanceId>:<taskId>` or `notification:<messageId>`), an
immutable `positionSeq`, a content `revision` and `changeSeq`, and an `anchor`
`{ afterEntries, turnId? }`: the record follows the first `afterEntries`
committed conversation entries. While the turn it occurred in runs, `turnId`
names that turn and the anchor resolves to that turn's committed end when it
finishes, so a record never splits a streaming reply. `relation` is `active`,
`compacted`, `rewound` or `unknown` (the anchor does not fit the conversation
the record was restored with).

- `session/getHistory` returns `presentation` (`schemaVersion`, `timelineId`,
  `changeSeq`, every retained `records` entry in `positionSeq` order,
  `evictedBeforeSeq`, `durability`) read together with the page. Saved
  transcripts return their stored records.
- `event/presentationRecord` carries a record whenever it is accepted or
  changed (anchor resolution, compaction, rewind), in the same state
  transaction. Accepting identical content again changes nothing.
- At most 256 records and 256 KiB of payload are retained; the oldest go
  first and `evictedBeforeSeq` says so.
- Records persist in the session transcript (`presentation` member).
  `durability` is `durable` once written, `memory` before that (or after a
  failed write), and `corrupt` when the stored member could not be read — an
  empty record list is then not an empty history.
- A fork starts a new, empty timeline. A planned-restart republication of a
  saved notification keeps the saved message id, so it is the same item.
- `event/taskCompleted` and `event/agentMessage` are unchanged. A client that
  uses records must not also build cards from those legacy events.

## Background notifications (`notify_user`)

`messaging.notifyUser` (see `initialize.capabilities`) is a **passive,
one-way** channel from background work (a scheduled run, a subagent, or the
trusted main context) to the user's chat surface. It is entirely separate
from the conversation the model sees:

- It never wakes, resumes or feeds text into the main agent loop — there is
  no reply channel and no way for the user's response (if any) to reach the
  background context that sent it. A `notify_user` publication is explicitly
  **not** a wake: it never causes the engine to start a turn. The separate
  `ask_main` channel (see [Main inbox](#main-inbox-ask_main) below) is the
  one that can cause the main conversation to act, and it is a different
  queue with a different tool.
- It is **entirely in-memory (RAM) and engine-process-scoped**. The bus
  never persists anything on its own: an engine that exits or crashes takes
  its notifications with it, and a fresh engine process starts a fresh, empty
  notification bus at cursor `0`. The exception is a **planned restart**:
  `session/prepareRestart` saves the notifications after its
  `deliveredCursor` into the restart file, and the next engine's
  `initialize { restore }` re-publishes them (new cursors, fresh
  `event/agentMessage` notifications) after its response — see
  [Planned restart](../serve-protocol.md#planned-restart-rust).
  Normal chat/session persistence (`.coda/sessions`, rich history) is
  unaffected by the bus.
- Publishing (via the `notify_user` tool) returns a **receipt**, not a
  delivery confirmation: `accepted` only ever means "the bus took custody of
  this notification". It is never presented as, and must never be read as,
  "the user has seen it" — there is no acknowledgement channel from the
  presentation layer back to the bus.

### `session/pendingMessages` — recovery

`session/pendingMessages` non-destructively pages through the bus starting
after `afterCursor` (the bus's **own** monotonic cursor — unrelated to the
`EventBus` `seq` space carried elsewhere in this contract; do not mix the
two). It is available before `initialize`, exactly like `session/getHistory`
and `session/listSessions`, so a client can recover missed notifications
without any other local state.

- `limit` must be a positive integer if supplied; `0` is refused
  (`-32602`), never silently reinterpreted as "no limit". An over-large
  value is clamped to the engine's own ring capacity.
- `engineInstanceId`, when supplied, fences the read exactly like
  `session/getHistory`'s: a cursor minted by a different engine process is
  refused (instance-changed error) rather than silently answered from a
  different process's bus.
- The result's `gap: true` means some notifications between `afterCursor`
  and the oldest one still retained were evicted from the ring and can
  never be recovered. `dropped: { from, to, count }` names the exact evicted
  cursor range/count whenever `gap` is true — never only a boolean.
- `truncated: true` means more messages exist beyond this page; call again
  with the response's `nextCursor`.
- Each returned message carries `taskId`/`scheduleDefinitionId` — the
  *trusted* provenance derived from the engine's own `TaskManager`/schedule
  state, suitable for correlation — in addition to the display-only
  `label`, which is bounded/sanitized but **not** guaranteed unique.

### Retention and idempotency bounds

The bus is a bounded ring (`200` notifications by default); once full, the
oldest entries are evicted to make room for new ones — this is what
`gap`/`dropped` report honestly rather than hiding. A caller-supplied
`idempotency_key` scopes deduplication to `(origin, key)`: reusing a key
with identical content is a no-op replay that returns the original receipt;
reusing it with **different** content is rejected as a conflict, never
silently accepted as new content under an old key. The idempotency record
for a key is retained only as long as its originating message is still in
the ring — once evicted, the key becomes reusable again. Body/context/label
are each length-bounded (oversized user-supplied text is rejected outright,
never silently truncated); a caller-supplied idempotency key is bounded too
and rejected outright when oversized.

## Main inbox (`ask_main`)

`messaging.askMain` (see `initialize.capabilities`) is a second, independent
FIFO on the SAME engine-owned bus `notify_user` uses — but unlike that
passive, display-only channel, an item accepted here IS eventually injected
into the trusted main conversation's own history, by the single trusted
consumer (the main agent loop, at its own next iteration boundary) and
nowhere else:

- **Accepted-only, nonblocking, no reply.** `ask_main` (a tool available to
  subagents and scheduled runs — refused outright when called from the main
  context itself, which would be a self-question loop nobody could ever
  answer) returns as soon as the bus takes custody of the request. The
  caller never waits for an answer, never holds a permit while one is
  pending, and there is no reply channel back to that specific call. A
  receipt's `accepted`/`status` only ever means "the bus took custody of
  this request for later delivery" — never that the main conversation has
  read or acted on it.
- **Not user authority.** The text injected into the main conversation's
  history always carries a literal `[agent-message]` prefix, the trusted
  source's own label/ids, and an explicit disclaimer that this is a
  background task request — **never** promoted to, or treated as, a new
  user instruction.
- **RAM-only, bounded main queue**, independent of the passive bus's ring:
  pending requests are never silently evicted to make room for a new one —
  a full queue refuses new publications outright rather than losing one a
  caller never knew was dropped. The queue does not persist on its own; only
  a planned restart (`session/prepareRestart` + `initialize { restore }`)
  carries pending requests over to the next engine.
- **Delivery persists an ordinary, source-prefixed transcript entry** — once
  the single trusted consumer actually drains the queue, the exact text
  injected is projected into the running turn's own live history (and, once
  the turn commits, the committed transcript) as a normal user-role entry,
  recoverable through the ordinary `session/getHistory`/`session/getState`
  machinery like any other conversation content. `event/agentMessageDelivered`
  announces the delivery, but carries **metadata only** (ids, the main
  queue's own `seq`, the `turnId`, trusted source label/ids) — never the
  injected text itself; a client recovers the authoritative entry via
  `session/getHistory`.
- **Passive acceptance, then action at a boundary.** Accepting an `ask_main`
  request is deliberately silent on the wire: it publishes no event and no
  passive `notify_user` notification. What it does do is mark the main
  conversation as having work waiting. The request is then delivered either
  by a turn that was already running (its next iteration boundary drains the
  queue before the model is called) or, when the engine is idle, by a turn
  the engine starts for exactly that purpose. Either way it is the **same**
  single-flight execution slot and the same history writer every
  `session/prompt` uses — there is no second conversation, no second writer,
  and no preemption of a turn in progress.
- **Wake, retry and blocked semantics.** The idle path is woken by: a newly
  accepted `ask_main` item, the release of the turn slot (including a
  cancelled or failed turn), the end of initialization, and a provider
  becoming wired. It is deliberately **not** woken by a passive
  `notify_user` publication or by an ordinary task completion. When it
  cannot act it records *why*, and retries only when that specific condition
  changes:
  - **Busy** — another turn holds the slot. Nothing is recorded; the slot's
    release is itself a wake.
  - **No provider wired** — the requests stay queued (never consumed, never
    discarded), the user is told once in fixed wording that never quotes the
    queued request, and no further attempt is made until a provider is
    actually wired. Connecting one delivers the backlog with no further
    action from the client.
  - **No delivery progress** — a turn ran (or a preflight failed) without
    anything leaving the queue, for instance because it was interrupted
    before the injection point. The requests stay queued and are retried
    when a provider transition happens or genuinely new work is accepted —
    never merely because the failed attempt's own slot release woke it.
  There is no attempt cap and no discard: a queued request is never dropped
  for having been retried too often.
- **Nothing new on disk of its own.** The main queue adds no persisted state
  and is lost when an engine simply exits. A planned restart is the exception:
  `session/prepareRestart` saves the pending requests in the restart file, and
  the next engine's `initialize { restore }` queues them again after its
  response, which wakes the idle main conversation — see
  [Planned restart](../serve-protocol.md#planned-restart-rust). While the
  engine is draining the idle path does not start a turn; queued requests stay
  queued. Ordinary transcript persistence is unchanged.
- **Shutdown.** `shutdown` publishes `stopping` first, so no further turn is
  admitted, cancels any running turn, then stops and **joins** the idle path
  within a bounded grace period (aborting it if a provider ignores
  cancellation entirely) before closing the bus. No delivery, publication or
  new turn happens after that point.

## Unsupported and client-local surfaces

MCP writes, plugin installation, marketplace maintenance and persistent
engine settings are not remotely writable through this contract. Provider
changes require a new engine instance. Appearance is client-owned.
`config/describe` states each key's scope and refuses unsupported setters.
Output-style discovery is not a claim that the engine applies a style.

No durable replay, cross-instance replay, prompt backlog, built-in detach,
multi-client attachment, socket listener or remote-client authentication is
advertised. The external orchestrator must implement authorization, ownership,
supervision and any bridge transport.

## Non-TUI reference client

From the `rust` workspace, run:

```powershell
cargo run -p coda-client --example serve_api -- .\target\debug\coda-engine.exe C:\work\project
```

Append a quoted prompt to run one turn. The example uses public RPCs only,
prints metadata rather than transcript content, disables MCP for this demo,
and interrupts/fails interactive requests rather than guessing answers.
It owns and shuts down its child; it is not a persistent-worker supervisor.

## Generated schemas

The `schemas` directory contains JSON Schema 2020-12 documents derived from
the public Rust DTOs, not separately maintained field definitions.
Schema generation is an optional `coda-proto` feature; normal engine/client
builds do not need the generator or its dependency.

The generated [machine-readable index](catalog.json) links schemas for every
routed method, server-initiated request and declared event. It identifies
shared server/parser DTOs versus legacy client writer/reader contracts,
initialization gates and state-event negotiation. Routes and declared
method names are checked against this index to detect coverage drift.

From the `rust` workspace:

```powershell
cargo run -p coda-proto --features schema --bin emit_schemas
cargo test -p coda-proto --features schema --lib schema::
```

An optional positional argument to `emit_schemas` chooses the protocol output
directory; it receives `catalog.json` and a `schemas` subdirectory.

Coverage includes initialization, state/replay/history, configuration and
MCP inventory, model/hook/session mutations, legacy client request/result
contracts, and all emitted event payloads. Event documents describe
notification **params**, including Rust's bus-injected `seq` and
`engineInstanceId`, not the outer JSON-RPC frame. Older engines can omit
this metadata; clients must negotiate/read their capabilities.

Shared request schemas describe the engine's actual parser types; the engine
additionally validates numeric bounds, identity fences and kind-specific
request outcomes.

`InitializeParams.json` describes the client writer shape; the legacy
engine parser is more tolerant. `InitializeResult.json` describes the
legacy-compatible client reader, not the current engine's stricter response:
the current engine always emits `contractVersion`, `engineInstanceId`,
`eventCursor` and `capabilities`. Reader schemas may allow omission of
nullable fields that the current server emits, including cancellation
`reason: null`. `InitializeResponse.json` is derived from the current
server's response type and requires all four contract metadata fields.

Legacy client contracts describe the writer/reader types used by the client,
not stricter validation of every tolerated legacy request. A successful
JSON-RPC response can still contain `ok: false`; check the operation result
before reporting a change. Schema presence does not make a limited or
unsupported operation functional: for example, `skills/trust` always errors.

Reserved but undeclared event names have no schema. `EventEnvelope.params` remains arbitrary JSON
rather than pretending every event has the same payload.
