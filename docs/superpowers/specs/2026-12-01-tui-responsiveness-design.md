# TUI responsiveness and bounded overhead — design

Date: 2026-12-01. Source request: "consistently responsive Coda TUI with
efficient, bounded overhead" (source inspected at 7b901ca, Coda 0.1.191).

## Decision

Keep **one ordered UI reducer** (`App` on the event-loop task). Move
external waits out of it, make transcript layout incremental, and bound the
overhead that was unbounded. No framework rewrite, no unrestricted workers,
no protocol change. Delivered as three independently verifiable PRs,
highest measured impact first; each PR is measured before and after.

Rejected: higher FPS / timer redraws (masks symptoms, more work); render
caching alone (leaves inline waits and waiter leaks); a rewrite (no evidence
it is needed).

## PR 1 — measurement harness, render cache, narrow invalidation

**Measurement.** A release-mode, opt-in benchmark (ignored test in
`coda-tui`, run with `--ignored --nocapture`) builds a synthetic, private-
data-free transcript (prose, tables, code, diffs, Unicode, long URLs) of a
stated size and times the real `App::layout_frame` path for: a status-only
event, a streaming delta appended to the tail, a resize, and a fold toggle.
It reports p50/p95/p99/max per operation and the hardware/fixture
parameters. The same harness runs on the baseline commit and after the
change.

**Revisions.** `Transcript` assigns every block a revision from a
process-wide counter, kept parallel to `blocks` (like `meta`). Every
`&mut self` path that can change what a block renders gives the affected
blocks a fresh revision; structural paths that are rare and hard to track
precisely (`replace_conversation`, `clear`, `blocks_mut`) refresh every
revision, which costs one full render exactly as today. A transcript-wide
`revision()` changes whenever anything that affects layout changes (block
content, folds, tool-group boundaries/expansion, task-card expansion).

**Render cache.** `render_pass` caches each rendered *segment* (one block,
or one completed tool group in Summary mode, which depends on its
neighbours) keyed by the member blocks' revisions, width, display mode and
the segment's own expansion flag. Card chrome and separators are still
produced by the pass, so block-start indices, fold headers, selection and
hit-testing come from the same single pass as before. Entries not used by
either of the two most recent passes are evicted, so the cache holds at
most the loaded blocks at the two widths the scrollbar decision needs
(full width and full width minus the scrollbar column) and never grows with
every width ever visited. Unit tests (cfg(test)) cross-check that a cached
pass equals a fresh pass after every mutation path.

**Narrow invalidation.** `App::apply` no longer forces a relayout. The
layout is rebuilt when the transcript revision, display mode or width
changed; status-only events (usage, activity, spinner, hints) redraw from
the existing rows. The full-width-first scrollbar measurement is kept
unchanged — it is now served from the cache.

## PR 2 — external waits off the reducer; bounded completion drain

**Settle reads as tracked operations.** `session/getState`,
`session/getHistory` and `session/pendingMessages` reconciliation reads are
split into *issue* (synchronous: captures the fence/watermark, sends the
request) and *complete* (synchronous: the existing handling, unchanged). The
event loop holds at most one such read in flight and polls it in its
`select!`, with the same timeout and recovery backoff. While it is in
flight:

- terminal input, local editing, scrolling, selection, surfaces and frame
  timers keep running;
- engine notifications, turn outcomes, interrupt acknowledgements and
  auth/aside/MCP replies are **not consumed** (they stay queued), so the
  ordering between a read and the events around it is exactly what it was
  when the read was awaited inline;
- engine-bound actions (submissions, slash commands, `!` commands, surface
  actions, background-all) are **deferred** in a small bounded FIFO and run,
  in order, as soon as the read completes; a hint says so. Nothing is
  replayed automatically after a failure, and nothing is dropped silently.

Tests keep using `settle_with_engine_at(..).await`, which issues and awaits
the same operations in the same order.

**`!` shell escape off the reducer.** The command runs in a spawned task
with the same shell, timeout, output cap, `kill_on_drop` and hidden
console. At most one runs at a time; its output returns over a channel and
is added as the same command-output block. The task is aborted (killing
the process) on teardown.

**Bounded completion drain.** Turn completion still applies every frame
queued before the outcome, but in chunks of at most a fixed budget per loop
iteration, with input and frames serviced in between; the turn is finished
only after the last owed frame. No reply can be split or lose its tail.

## PR 3 — cancellation-safe request bookkeeping

`Connection::request` removes its waiter when its future is dropped (a
timeout, a cancelled caller). `send_request` keeps its public signature;
waiters whose receiver was dropped are swept when the map grows past a
threshold that doubles with the live size (amortised O(1)). A late response
for a removed id is logged and ignored — no tombstone table. Connection
close still fails every remaining waiter exactly once.

## Deferred (with reasons; see the final report)

- Bounding the client/serve transport channels: needs an explicit
  overflow/backpressure policy and its own review (request §8); no
  measurement here shows queue growth in normal use.
- Shared link destinations in `coda-render::line`: owned by the concurrent
  links/colours work, which is changing those types right now.
- Incremental Markdown for a single huge streaming block; making slash
  command RPCs non-blocking.

## Testing

Deterministic tests: cache equivalence across every mutation path; a
status-only event does not re-render; an append re-renders only the tail;
a silent settle read does not block local input and defers submissions; a
turn finish with a large backlog applies every frame in order before
finishing; abandoned requests do not accumulate waiters. Timing is
measured by the opt-in benchmark, never asserted in ordinary tests.
