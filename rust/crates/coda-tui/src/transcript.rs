//! The transcript: the ordered list of blocks that make up a conversation.
//!
//! A block is a logical unit (one user message, one assistant reply, one batch
//! of tool calls). Blocks are rendered to rows on demand, because the row count
//! depends on the viewport width and must be recomputed on resize.

use std::sync::atomic::{AtomicU64, Ordering};

use coda_proto::Correlation;
use coda_render::text;
use coda_render::theme::Role;
use coda_render::tool::{CallStatus, ToolActivity, ToolDisplayMode, ToolSummary};
use coda_render::{links, markdown, Gutter, RenderLine, MARKER_CELLS};

use crate::render::glyphs;
use crate::timeline::{self, Anchor, ConversationLayout, Fence, Order, Placement, RecordPlacement, Slot};

/// Heads the historical area: records and local output whose place in the
/// conversation is not in the loaded history.
pub const HISTORICAL_MARKER: &str = "Earlier activity: its original place in the conversation is \
     not in the loaded history (compacted, rewound, restored or not loaded), so it is shown here \
     rather than as new.";

/// What a rebuild did with the blocks it kept, for diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RebuildStats {
    pub records: u32,
    pub placed: u32,
    pub historical: u32,
    pub local: u32,
}

/// Identifies a batch of tool calls within a turn.
///
/// Both components are optional because the engine may omit them; two batches
/// with no ids at all are treated as the same batch, which matches the
/// single-threaded case where that is the only sensible reading.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityKey {
    pub root_turn_id: Option<String>,
    pub activity_id: Option<String>,
}

impl ActivityKey {
    pub fn from_correlation(correlation: &Correlation) -> Self {
        Self {
            root_turn_id: correlation.root_turn_id.clone(),
            activity_id: correlation.activity_id.clone(),
        }
    }
}

/// Whether two correlations name the same individual call.
///
/// Requires a `call_id`: without one there is nothing to distinguish two calls
/// to the same tool, so callers must fall back to a positional match.
///
/// A `call_id` alone is **not** an identity. Provider tool-call ids are only
/// unique within one request, and since the transcript can now be rehydrated
/// from stored history the same id genuinely appears twice in one buffer: once
/// on a replayed call from an earlier turn, once on a live one. So when both
/// sides name a turn or a batch, those have to agree too — otherwise a live
/// result would rewrite a historical call that merely shares an id, silently
/// replacing the wrong output. Either side omitting them (a legacy engine, an
/// old transcript) falls back to the previous behaviour rather than refusing
/// to match at all.
pub fn same_call(a: &Correlation, b: &Correlation) -> bool {
    if a.call_id.is_none() || a.call_id != b.call_id || a.source_id != b.source_id {
        return false;
    }
    let agrees = |left: &Option<String>, right: &Option<String>| match (left, right) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    };
    agrees(&a.root_turn_id, &b.root_turn_id) && agrees(&a.activity_id, &b.activity_id)
}

/// Severity of a notice block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

impl NoticeLevel {
    fn role(self) -> Role {
        match self {
            NoticeLevel::Info => Role::Notification,
            NoticeLevel::Warning => Role::Warning,
            NoticeLevel::Error => Role::Error,
        }
    }
}

/// What the user decided about a permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Pending,
    Allowed,
    Denied,
}

/// How the flattened row list groups a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptStyle {
    /// One block after another, separated by a blank row. The original,
    /// unchanged behaviour — kept so existing plain-mode tests and helpers
    /// still describe exactly what they always described.
    #[default]
    Plain,
    /// Groups one delivered user message and everything that follows — the
    /// reply, its tools, its reasoning, any notices — until the next
    /// delivered user message, into a card separated by blank spacing.
    ///
    /// Presentation only: the underlying `Vec<Block>` and provider history
    /// are unchanged: cards are chrome rows inserted around the same blocks
    /// `Plain` would have drawn, computed in the same single pass.
    Cards,
}

/// Blank spacing marking a card boundary.
///
/// Wholly decorative (`is_chrome`): it must never enter a copy, and a click
/// on it must never resolve to a fold, no matter what the block-start
/// arithmetic around it happens to look like.
fn card_separator() -> RenderLine {
    RenderLine::separator().as_chrome()
}

/// One logical unit of the transcript.
#[derive(Debug, Clone)]
pub enum Block {
    /// A message the user sent, or has queued while the agent is busy.
    User {
        text: String,
        /// `HH:mm` shown right-aligned on the first row.
        timestamp: String,
        /// Queued but not yet delivered to the engine.
        pending: bool,
        /// Steering queue id, used to match a delivery notification exactly.
        queue_id: Option<String>,
    },
    /// Assistant prose, rendered as markdown.
    Assistant { text: String, complete: bool },
    /// Model reasoning.
    ///
    /// Foldable: collapsed live blocks preview the last line of reasoning;
    /// completed blocks show only their header. Expansion is explicit unless
    /// Full display mode is selected.
    Thinking {
        text: String,
        elapsed_ms: i64,
        tokens: Option<i32>,
        complete: bool,
        expanded: bool,
        /// Local `HH:mm` the reasoning finished, frozen once set.
        ///
        /// `None` until `ThinkingComplete` arrives, and never recomputed
        /// after: a duplicate or late completion event must not change what
        /// is already shown as done.
        done_at: Option<String>,
    },
    /// A batch of tool calls made in one agent step.
    ///
    /// A turn can produce several batches: once assistant text or another block
    /// follows, later calls open a new batch rather than reopening this one.
    /// The correlation ids identify which batch owns a given result.
    Tools {
        activity: ToolActivity,
        /// Identifies the batch, from the engine's correlation ids.
        key: ActivityKey,
        /// Correlation of each call, parallel to `activity.calls`.
        calls: Vec<Correlation>,
    },
    /// A status or error line.
    Notice { text: String, level: NoticeLevel },
    /// A notice *derived from the current history view* — a missing-call
    /// warning, a range omission, live-history truncation.
    ///
    /// Rendered identically to [`Block::Notice`] but owned differently: it is
    /// a statement about a view, so when that view is replaced by a healthy
    /// rebuild the statement goes with it. Classifying these as client-owned
    /// meant a warning outlived the history that justified it, and repeated
    /// rebuilds stacked up copies of a problem that no longer existed.
    HistoryNotice { text: String, level: NoticeLevel },
    /// A permission request and its outcome.
    Permission {
        tool: String,
        preview: String,
        decision: PermissionDecision,
    },
    /// A question the agent asked and the answer given.
    Question {
        question: String,
        answer: Option<String>,
    },
    /// Output from a slash command.
    CommandOutput { text: String },
    /// A git diff requested via `/diff`.
    Diff { raw: String },
    /// A marker separating resumed sessions.
    SessionBoundary { id: String },
    /// A passive, one-way notification from a background context (a
    /// scheduled run, a subagent, or trusted main), delivered via
    /// `notify_user` (Stage 2). Distinct from `Notice` (a client-local
    /// status line) and from `Assistant` (foreground model prose): this is
    /// engine-owned content, badged with its source, that the client only
    /// ever displays — it never re-enters the conversation the model sees.
    AgentMessage {
        /// Stable id from the engine's message bus; used for dedup across
        /// live delivery, recovery, and engine replacement resets.
        id: String,
        /// Bounded, sanitized origin label ("nightly audit", "main", ...).
        label: String,
        text: String,
        context: Option<String>,
        /// `"scheduledTask"` | `"subagent"` | `"main"`.
        source: String,
        /// The trusted task id this notification is scoped to (`None` for
        /// `source == "main"`). Not rendered directly, but carried so a
        /// future surface (or `/tasks`) can correlate a notification back to
        /// its task without re-deriving it from the (non-unique) label.
        task_id: Option<String>,
        /// The scheduled definition id this notification originated from,
        /// set exactly when `source == "scheduledTask"`.
        schedule_definition_id: Option<String>,
    },
    /// A main-agent background task that finished, as a foldable card.
    ///
    /// Collapsed it is one header row naming the task by title (a legacy task
    /// without a title previews its instructions instead); expanded it shows
    /// the full instructions. The task's report is never part of the card.
    /// Expansion lives in [`Transcript`], keyed by session and task id.
    TaskCompletion {
        session_id: Option<String>,
        task_id: String,
        /// `completed` | `failed` | `stopped`, shown verbatim.
        status: String,
        kind: Option<String>,
        title: Option<String>,
        /// The task's full prompt.
        instructions: String,
    },
    /// The report a background task's completion delivered to the model,
    /// shown only when no card for that occurrence can be found (a forked
    /// session, an evicted record). Part of the conversation, never an
    /// operator prompt: collapsed it is one header row, expanded the original
    /// report. Nothing is invented for it — no title, no instructions.
    TaskCompletionReport {
        /// The occurrence's identity (presentation item id, else inbox id):
        /// keys the expansion state.
        key: String,
        task_id: Option<String>,
        text: String,
    },
    /// The startup banner: wordmark plus session details.
    ///
    /// Rendered in the transcript rather than written to the raw console, so it
    /// scrolls, reflows and can be selected like any other content.
    Banner {
        /// The wordmark rows, carried separately so they keep the brand colour.
        wordmark: Vec<String>,
        /// Version, cwd, provider and model.
        details: Vec<String>,
    },
}

impl Block {
    /// Whether this block belongs to this client rather than to the engine's
    /// conversation.
    ///
    /// The distinction is load-bearing: a `session/getHistory` read is
    /// authoritative over everything it *can* describe, and it cannot
    /// describe the startup banner, a local notice, the output of a slash
    /// command or a `/diff`. Those are the terminal's own, so a rebuild
    /// replaces the conversation around them rather than through them.
    ///
    /// Permission outcomes and answered questions are here for a different
    /// reason: they are records of what the operator did *at this terminal*.
    /// The engine's rich history describes the conversation the model saw and
    /// carries neither, so dropping them on a rebuild would not "reload" them
    /// from anywhere — it would erase the only record that they happened.
    pub fn is_client_owned(&self) -> bool {
        matches!(
            self,
            Block::Banner { .. }
                | Block::Notice { .. }
                | Block::CommandOutput { .. }
                | Block::Diff { .. }
                | Block::SessionBoundary { .. }
                | Block::Permission { .. }
                | Block::Question { .. }
                | Block::AgentMessage { .. }
                | Block::TaskCompletion { .. }
        )
    }

    /// The expansion key of a task card: `(session id, task id)`.
    fn task_card_key(&self) -> Option<(String, String)> {
        match self {
            Block::TaskCompletion { session_id, task_id, .. } => {
                Some((session_id.clone().unwrap_or_default(), task_id.clone()))
            }
            Block::TaskCompletionReport { key, .. } => Some((REPORT_KEY_SCOPE.to_string(), key.clone())),
            _ => None,
        }
    }

    /// Renders a task completion card, collapsed or expanded. Empty for any
    /// other block.
    pub fn render_card(&self, width: usize, expanded: bool) -> Vec<RenderLine> {
        if let Block::TaskCompletionReport { task_id, text, .. } = self {
            return render_report(task_id.as_deref(), text, width, expanded);
        }
        let Block::TaskCompletion { task_id, status, title, instructions, .. } = self else {
            return Vec::new();
        };
        let width = width.max(1);
        let title = title.as_deref().map(text::sanitize);
        let role = if status == "failed" {
            NoticeLevel::Error.role()
        } else {
            NoticeLevel::Info.role()
        };
        let marker = if expanded { glyphs::FOLD_EXPANDED } else { glyphs::FOLD_COLLAPSED };
        let mut out = vec![task_card_header(status, title.as_deref(), task_id, marker, width, role)];

        let (gutter, content) = if width > MARKER_CELLS {
            (Gutter::Continuation, width - MARKER_CELLS)
        } else {
            (Gutter::None, width)
        };
        if expanded {
            let label = text::truncate_with_ellipsis("Instructions", content);
            out.push(RenderLine::new(label, Role::ThinkingHeader).with_gutter(gutter));
            if instructions.trim().is_empty() {
                for chunk in text::wrap("(no instructions recorded)", content) {
                    out.push(RenderLine::new(chunk, Role::Notification).with_gutter(gutter));
                }
            } else {
                for line in instructions.lines() {
                    for chunk in text::wrap_preformatted(&text::sanitize(line), content) {
                        out.push(RenderLine::new(chunk, Role::Notification).with_gutter(gutter));
                    }
                }
            }
        } else if title.is_none() {
            let flat = text::sanitize(instructions).split_whitespace().collect::<Vec<_>>().join(" ");
            if !flat.is_empty() {
                let mut lines = text::wrap(&flat, content);
                if lines.len() > 2 {
                    let mut second = std::mem::take(&mut lines[1]);
                    second.push_str(" …");
                    lines[1] = text::truncate_with_ellipsis(&second, content);
                }
                lines.truncate(2);
                for chunk in lines {
                    out.push(RenderLine::new(chunk, Role::Notification).with_gutter(gutter));
                }
            }
        }
        out
    }

    /// Whether this block can still receive streamed content.
    pub fn is_open(&self) -> bool {
        match self {
            Block::Assistant { complete, .. } => !complete,
            Block::Thinking { complete, .. } => !complete,
            Block::Tools { activity, .. } => !activity.complete,
            _ => false,
        }
    }

    /// Renders the block to rows for a viewport of `width` cells.
    pub fn render(&self, width: usize, mode: ToolDisplayMode) -> Vec<RenderLine> {
        let width = width.max(1);
        match self {
            Block::User {
                text,
                timestamp,
                pending,
                ..
            } => render_user(text, timestamp, *pending, width),
            Block::Assistant { text, complete } => render_assistant(text, *complete, width),
            Block::Thinking {
                text,
                elapsed_ms,
                tokens,
                complete,
                expanded,
                done_at,
            } => render_thinking(
                text,
                *elapsed_ms,
                *tokens,
                *complete,
                *expanded,
                done_at.as_deref(),
                width,
                mode,
            ),
            Block::Tools { activity, .. } => activity.render(mode, width),
            // Rendered identically: the two differ only in ownership, so
            // sharing the arm is what keeps them looking the same.
            Block::Notice { text, level } | Block::HistoryNotice { text, level } => {
                wrap_lines(text, width)
                    .map(|chunk| RenderLine::new(chunk, level.role()))
                    .collect()
            }
            Block::Permission {
                tool,
                preview,
                decision,
            } => render_permission(tool, preview, *decision, width),
            Block::Question { question, answer } => {
                let text = match answer {
                    Some(answer) => format!("{question} {} {answer}", glyphs::ARROW_RIGHT),
                    None => question.clone(),
                };
                wrap_lines(&text, width)
                    .map(|chunk| RenderLine::new(chunk, Role::Question))
                    .collect()
            }
            Block::CommandOutput { text } => text
                .lines()
                .flat_map(|line| links::preformatted_rows(&text::sanitize(line), width))
                .map(|(chunk, row_links)| RenderLine::new(chunk, Role::Code).with_links(row_links))
                .collect(),
            Block::Banner { wordmark, details } => {
                // The wordmark is never wrapped: a broken figlet is worse than
                // one clipped by a narrow terminal.
                let mut lines: Vec<RenderLine> = wordmark
                    .iter()
                    .map(|row| {
                        RenderLine::new(text::truncate(&text::sanitize(row), width), Role::Heading)
                    })
                    .collect();
                lines.extend(details.iter().flat_map(|line| {
                    text::wrap_preformatted(&text::sanitize(line), width)
                        .into_iter()
                        .map(|chunk| RenderLine::new(chunk, Role::Notification))
                }));
                lines
            }
            Block::Diff { raw } => {
                let diff = coda_render::diff::parse(raw);
                if diff.is_empty() {
                    if raw.trim().is_empty() {
                        return text::wrap("No changes.", width)
                            .into_iter()
                            .map(|chunk| RenderLine::new(chunk, Role::Notification))
                            .collect();
                    }
                    // Unparseable but non-empty: render the raw text flat so the
                    // user can still read it (matches the C# legacy fallback).
                    return raw
                        .lines()
                        .flat_map(|line| {
                            text::wrap_preformatted(&text::sanitize(line), width)
                        })
                        .map(|chunk| RenderLine::new(chunk, Role::Code))
                        .collect();
                }
                coda_render::diff::render(&diff, width, false)
            }
            Block::AgentMessage { label, text, context, source, .. } => {
                let source_word = match source.as_str() {
                    "scheduledTask" => "scheduled",
                    "subagent" => "subagent",
                    "main" => "main",
                    other => other,
                };
                let mut lines = linked_wrap(
                    &format!("[{source_word}: {label}] {text}"),
                    width,
                    Role::CalloutNote,
                );
                if let Some(ctx) = context {
                    lines.extend(linked_wrap(ctx, width, Role::Notification));
                }
                lines
            }
            Block::TaskCompletion { .. } | Block::TaskCompletionReport { .. } => self.render_card(width, false),
            Block::SessionBoundary { id } => {
                let label = format!("{0}{0} session {id} {0}{0}", glyphs::RULE);
                text::wrap(&label, width)
                    .into_iter()
                    .map(|chunk| RenderLine::new(chunk, Role::Notification))
                    .collect()
            }
        }
    }
}

/// The one-row header of a task card; never wraps and never exceeds `width`.
///
/// Status and identity win on a narrow terminal: the title is elided first,
/// then dropped, then the fold marker gives way, and only then is the whole
/// row cut.
fn task_card_header(
    status: &str,
    title: Option<&str>,
    id: &str,
    marker: &str,
    width: usize,
    role: Role,
) -> RenderLine {
    let tag = format!("[{id}]");
    // Laid out like `disclosure_header`'s first row, but without its word
    // wrap, which would collapse the two-space gap before the id.
    let prefix = format!(" {marker} ");
    let chrome = text::width(&prefix);
    let budget = width.saturating_sub(chrome);
    let preferred = match title {
        Some(title) => {
            let lead = format!("Task {status}: ");
            let fixed = text::width(&lead) + 2 + text::width(&tag);
            (budget >= fixed + text::width(title).min(4)).then(|| {
                format!("{lead}{}  {tag}", text::truncate_with_ellipsis(title, budget - fixed))
            })
        }
        None => Some(format!("Task {status}  {tag}")).filter(|full| text::width(full) <= budget),
    };
    let compact = format!("Task {status} {tag}");
    let headline = match preferred {
        Some(headline) => headline,
        None if text::width(&compact) <= budget => compact,
        None if text::width(&compact) <= width || width <= chrome => {
            return RenderLine::new(text::truncate_with_ellipsis(&compact, width), role);
        }
        None => text::truncate_with_ellipsis(&compact, budget),
    };
    RenderLine::new(format!("{prefix}{headline}"), role).with_chrome_cells(chrome)
}

/// The expansion-key scope of a [`Block::TaskCompletionReport`], so it can
/// never share a key with a card of some session.
const REPORT_KEY_SCOPE: &str = "#task-report";

/// A task-completion report with no card: one header row collapsed, the
/// original report preformatted when expanded.
fn render_report(task_id: Option<&str>, text: &str, width: usize, expanded: bool) -> Vec<RenderLine> {
    let width = width.max(1);
    let marker = if expanded { glyphs::FOLD_EXPANDED } else { glyphs::FOLD_COLLAPSED };
    let prefix = format!(" {marker} ");
    let chrome = text::width(&prefix);
    let tag = task_id.map(|id| format!("  [{}]", text::sanitize(id))).unwrap_or_default();
    let headline = format!("Earlier task completion report (no card){tag}");
    let role = NoticeLevel::Info.role();
    let header = if width > chrome {
        RenderLine::new(
            format!("{prefix}{}", text::truncate_with_ellipsis(&headline, width - chrome)),
            role,
        )
        .with_chrome_cells(chrome)
    } else {
        RenderLine::new(text::truncate_with_ellipsis(&headline, width), role)
    };
    let mut out = vec![header];
    if expanded {
        let (gutter, content) = if width > MARKER_CELLS {
            (Gutter::Continuation, width - MARKER_CELLS)
        } else {
            (Gutter::None, width)
        };
        for line in text.lines() {
            for chunk in text::wrap_preformatted(&text::sanitize(line), content) {
                out.push(RenderLine::new(chunk, Role::Notification).with_gutter(gutter));
            }
        }
    }
    out
}

/// [`text::wrap`] rows in `role`, with plain URLs coloured and linked.
fn linked_wrap(source: &str, width: usize, role: Role) -> Vec<RenderLine> {
    let targets = links::merge_bare(source, Vec::new(), Some(Role::Link));
    text::wrap_mapped(source, width)
        .into_iter()
        .map(|row| {
            let (spans, row_links) = links::row_links(&row, &targets, 0);
            RenderLine::new(row.text, role).with_spans(spans).with_links(row_links)
        })
        .collect()
}

/// The rows of each line of `text`: a line break stays one.
fn wrap_lines(text: &str, width: usize) -> impl Iterator<Item = String> + '_ {
    text.split('\n').flat_map(move |line| text::wrap(line, width))
}

fn render_user(text: &str, timestamp: &str, pending: bool, width: usize) -> Vec<RenderLine> {
    let role = if pending { Role::PendingUser } else { Role::User };
    let content = width.saturating_sub(MARKER_CELLS).max(1);

    // The timestamp is reserved out of the first row only, with a one-cell gap
    // before it and the draw layer's own margin after it, so the text can never
    // run into the timestamp and the timestamp can never run into the
    // scrollbar.
    let stamp_width = if timestamp.is_empty() {
        0
    } else {
        text::width(timestamp) + 1 + crate::render::draw::RIGHT_TEXT_MARGIN
    };
    let first_budget = content.saturating_sub(stamp_width).max(1);

    // Sanitized first, so the URLs found are exactly the text displayed and no
    // control sequence ever reaches the draw layer.
    let text = text::sanitize(text);
    let text = text.trim_end_matches('\n').to_owned();
    let body = if pending {
        format!("[pending] {text}")
    } else {
        text
    };

    // Wrap the first line narrower, then the remainder at full width. The
    // rows keep their source pieces so URLs found in the whole body land on
    // the right cells of every fragment.
    let targets = links::merge_bare(&body, Vec::new(), Some(Role::Link));
    let first_line = body.split('\n').next().unwrap_or_default();
    let mut rows = text::wrap_mapped(first_line, first_budget);
    let add = |line: &str, skip: usize, rows: &mut Vec<text::WrappedRow>| {
        rows.extend(text::wrap_mapped(line, content).into_iter().map(|mut row| {
            row.offset_source(skip);
            row
        }));
    };
    if rows.len() > 1 {
        let consumed = rows[0].source_range().map_or(0, |range| range.end);
        let rest = &first_line[consumed..];
        let trimmed = rest.trim_start();
        rows.truncate(1);
        add(trimmed, consumed + rest.len() - trimmed.len(), &mut rows);
    }
    let mut start = first_line.len() + 1;
    for line in body.split('\n').skip(1) {
        add(line, start, &mut rows);
        start += line.len() + 1;
    }

    rows.into_iter()
        .enumerate()
        .map(|(i, row)| {
            let (spans, row_links) = if targets.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                links::row_links(&row, &targets, 0)
            };
            let mut line = RenderLine::new(row.text, role)
                .with_spans(spans)
                .with_links(row_links)
                .with_gutter(if i == 0 {
                    Gutter::UserMarker
                } else {
                    Gutter::Continuation
                })
                .with_fill(Role::UserBackground);
            if i == 0 && !timestamp.is_empty() {
                line = line.with_right_text(timestamp);
            }
            line
        })
        .collect()
}

fn render_assistant(text: &str, complete: bool, width: usize) -> Vec<RenderLine> {
    let content = width.saturating_sub(MARKER_CELLS).max(1);
    let rows = markdown::render_streaming(text, content, complete);

    rows.into_iter()
        .enumerate()
        .map(|(i, line)| {
            let gutter = if i == 0 {
                if complete {
                    Gutter::AgentComplete
                } else {
                    Gutter::AgentActive
                }
            } else {
                Gutter::Continuation
            };
            line.with_gutter(gutter)
        })
        .collect()
}

/// Formats a whole number of seconds as `Ns` under a minute, else `M:SS`.
/// The whole seconds a live reasoning header shows; the tick compares the
/// same value, so the row is re-rendered exactly when its text changes.
pub(crate) fn live_thinking_seconds(elapsed_ms: i64) -> i64 {
    elapsed_ms.max(0) / 1000
}

pub(crate) fn format_duration(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn render_thinking(
    body: &str,
    elapsed_ms: i64,
    tokens: Option<i32>,
    complete: bool,
    expanded: bool,
    done_at: Option<&str>,
    width: usize,
    mode: ToolDisplayMode,
) -> Vec<RenderLine> {
    // The body of a live block hangs under the header's inset — unless the
    // terminal is narrower than the inset itself, where an indent would push
    // every row past the right edge.
    let (body_gutter, content) = if width > MARKER_CELLS {
        (Gutter::Continuation, width - MARKER_CELLS)
    } else {
        (Gutter::None, width.max(1))
    };
    // Round half away from zero: `{:.0}` would round 4.5 to 4, which reads as
    // a stopwatch running backwards when the elapsed time ticks past .5.
    let seconds = (elapsed_ms as f64 / 1000.0).round() as i64;

    if mode == ToolDisplayMode::Hidden {
        return Vec::new();
    }

    // Nothing to open when the reasoning never arrived as text — a provider
    // that encrypts it sends only a signature. Offering a fold that expands to
    // an empty block would be a lie about what is behind it.
    let has_body = body.lines().any(|line| !line.trim().is_empty());

    // Full is the "show me everything" mode, so it opens every block without
    // needing a click; otherwise the block's own state decides.
    let open = has_body && (expanded || mode == ToolDisplayMode::Full);
    let marker = if !has_body {
        // Same width as a fold marker, so headers stay aligned in a column of
        // them even when this one has nothing to open.
        " "
    } else if open {
        glyphs::FOLD_EXPANDED
    } else {
        glyphs::FOLD_COLLAPSED
    };

    let headline = if complete {
        // A duration of zero means the clock never started, not that no time
        // passed: it only runs from the first delta, and encrypted reasoning
        // produces none. Claiming "0s" would be inventing a measurement.
        //
        // The local "done" time is appended only when known — never invented
        // — and is frozen at whatever `ThinkingComplete` reported, so a late
        // or duplicate completion event cannot make it jump.
        let suffix = done_at
            .map(|at| format!(" · done {at}"))
            .unwrap_or_default();
        match seconds {
            0 => format!("Thought{suffix}"),
            seconds => format!("Thought for {}{suffix}", format_duration(seconds)),
        }
    } else {
        let seconds = live_thinking_seconds(elapsed_ms);
        let duration = format_duration(seconds);
        match tokens {
            Some(tokens) => format!("Thinking... {duration} · {tokens} tok"),
            None => format!("Thinking... {duration}"),
        }
    };

    // The same disclosure header a tool summary draws: one inset marker, no
    // second icon, and the marker column excluded from a copy.
    let role = if complete {
        Role::ThinkingHeader
    } else {
        Role::Notification
    };
    let mut out = coda_render::line::disclosure_header(&headline, marker, width, role);

    if complete {
        if open {
            let gutter = if width > Gutter::ThinkingBody.cells() {
                Gutter::ThinkingBody
            } else {
                Gutter::None
            };
            let body_width = width.saturating_sub(gutter.cells()).max(1);
            for line in markdown::render_streaming(body, body_width, true) {
                // Keep Markdown layout, but reasoning stays visually subordinate
                // instead of inheriting answer/code/link colors. Links stay
                // clickable; hover underlines them.
                out.push(
                    RenderLine::new(line.text, Role::ThinkingBody)
                        .with_links(line.links)
                        .with_gutter(gutter),
                );
            }
        }
        return out;
    }

    if open {
        for line in markdown::render_streaming(body, content, false) {
            out.push(line.with_gutter(body_gutter));
        }
        return out;
    }

    // Collapsed: the last line of reasoning. It is the part that says where
    // the model actually got to, and one line costs nothing when a turn
    // produces a dozen of these.
    if let Some(last) = body.lines().map(str::trim).filter(|l| !l.is_empty()).next_back() {
        for chunk in text::wrap(last, content) {
            out.push(RenderLine::new(chunk, Role::Notification).with_gutter(body_gutter));
        }
    }

    out
}

fn render_permission(
    tool: &str,
    preview: &str,
    decision: PermissionDecision,
    width: usize,
) -> Vec<RenderLine> {
    let (suffix, role) = match decision {
        PermissionDecision::Allowed => (
            format!(" {} allowed", glyphs::ARROW_RIGHT),
            Role::PermissionApproved,
        ),
        PermissionDecision::Denied => (
            format!(" {} denied", glyphs::ARROW_RIGHT),
            Role::Permission,
        ),
        PermissionDecision::Pending => (String::new(), Role::Question),
    };
    let text = format!("{tool} {preview}{suffix}");
    text::wrap(&text, width)
        .into_iter()
        .map(|chunk| RenderLine::new(chunk, role))
        .collect()
}

/// The ordered blocks of a conversation, plus a cache of their row counts.
#[derive(Debug, Default)]
pub struct Transcript {
    blocks: Vec<Block>,
    /// Where each block belongs, parallel to `blocks`: what a rebuild keeps
    /// and where it puts it back.
    meta: Vec<Placement>,
    /// The conversation position new local blocks are anchored to.
    fence: Fence,
    /// Creation order of retained blocks on this client.
    next_seq: u64,
    expanded_tool_groups: std::collections::BTreeSet<usize>,
    tool_group_boundaries: std::collections::BTreeSet<usize>,
    /// Expanded task cards by `(session id, task id)`, not by index, so the
    /// state survives streaming, rehydration and duplicate titles.
    expanded_task_cards: std::collections::BTreeSet<(String, String)>,
    /// Content revision of each block, parallel to `blocks`: a fresh value
    /// whenever that block may have changed.
    revs: Vec<u64>,
    /// Changes on every mutation that can change the rendered rows or the
    /// block starts. See [`Transcript::revision`].
    revision: u64,
    /// Rows of recently rendered segments, reused while their blocks are
    /// unchanged.
    cache: std::cell::RefCell<RenderCache>,
    #[cfg(test)]
    rendered: std::cell::Cell<usize>,
}

/// What one segment of a pass is drawn as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    /// A run of completed tool batches drawn as one summary.
    ToolGroup,
    TaskCard,
    Block,
}

/// A unit the pass renders in one go: one block, or one tool group.
struct Segment {
    kind: SegmentKind,
    range: std::ops::Range<usize>,
    /// Expanded, for a tool group or a task card.
    flag: bool,
}

struct CacheEntry {
    /// The revision of every block in the segment.
    revs: Vec<u64>,
    mode: ToolDisplayMode,
    flag: bool,
    kind: SegmentKind,
    rows: Vec<RenderLine>,
    /// The generation of the last pass that used it.
    used: u64,
}

/// Rendered segment rows keyed by the segment's first block revision and the
/// width; an entry is reused only when every input of its rendering matches.
#[derive(Default)]
struct RenderCache {
    generation: u64,
    entries: std::collections::HashMap<(u64, usize), CacheEntry>,
}

impl std::fmt::Debug for RenderCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderCache")
            .field("generation", &self.generation)
            .field("entries", &self.entries.len())
            .finish()
    }
}

/// Process-wide, so a transcript assigned over another never reuses one of
/// its revisions.
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

fn fresh_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

fn completed_tools(block: &Block) -> bool {
    matches!(block, Block::Tools { activity, .. }
        if activity.complete && !activity.calls.is_empty()
            && activity.calls.iter().all(|call| call.status.is_terminal()))
}

/// Resolves a batch's unfinished calls when it ends.
fn finalize_activity(activity: &mut ToolActivity) {
    for call in &mut activity.calls {
        call.status = match call.status {
            CallStatus::Pending => CallStatus::Skipped,
            CallStatus::Running | CallStatus::AwaitingApproval => CallStatus::Cancelled,
            settled => settled,
        };
    }
    activity.complete = true;
}

/// Marks one block as no longer able to receive streamed content.
fn close_block(block: &mut Block) {
    match block {
        Block::Assistant { complete, .. } => *complete = true,
        Block::Thinking { complete, .. } => *complete = true,
        Block::Tools { activity, .. } => finalize_activity(activity),
        _ => {}
    }
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn push(&mut self, block: Block) {
        let placement = self.classify(&block);
        self.blocks.push(block);
        self.meta.push(placement);
        self.revs.push(fresh_revision());
        self.touch();
    }

    /// Identifies what the transcript would render: equal revisions render
    /// equal rows and block starts at the same width and display mode.
    ///
    /// Every mutation that can change a row or a block start moves it to a
    /// process-wide fresh value, so it also differs from the revision of any
    /// other transcript ever mutated in this process. Two transcripts that
    /// were never mutated share the default `0`, and render identically.
    /// Moving the fence does not change it: placements are not drawn.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn touch(&mut self) {
        self.revision = fresh_revision();
    }

    /// Marks the block at `index` as changed.
    fn touch_block(&mut self, index: usize) {
        if let Some(rev) = self.revs.get_mut(index) {
            *rev = fresh_revision();
        }
        self.touch();
    }

    #[cfg(test)]
    fn touch_all(&mut self) {
        for rev in &mut self.revs {
            *rev = fresh_revision();
        }
        self.touch();
    }

    /// Where each block belongs; parallel to [`Self::blocks`].
    pub fn placements(&self) -> &[Placement] {
        &self.meta
    }

    pub fn fence(&self) -> Fence {
        self.fence
    }

    /// Records what the client knows about the conversation now. When a turn
    /// is no longer running, blocks anchored to "the end of the running turn"
    /// learn where that end is.
    pub fn set_fence(&mut self, fence: Fence) {
        self.fence = fence;
        if fence.turn_running {
            return;
        }
        for placement in &mut self.meta {
            if let Some(anchor) = placement.anchor_mut() {
                // The turn ended where the conversation now ends, in whatever
                // epoch it ended on: a turn that compacted itself moves the
                // epoch, and its own output still belongs at its end.
                if let Anchor::TurnEnd { .. } = *anchor {
                    *anchor = Anchor::Entries { epoch: Some(fence.epoch), after: fence.committed };
                }
            }
        }
    }

    /// The position a block created now belongs to.
    fn current_anchor(&self) -> Anchor {
        if self.fence.turn_running {
            Anchor::TurnEnd { epoch: self.fence.epoch }
        } else if !self.meta.contains(&Placement::Conversation) {
            // Nothing of the conversation has been shown yet: whatever is on
            // screen precedes it, as the user saw it.
            Anchor::Start
        } else {
            Anchor::Entries { epoch: Some(self.fence.epoch), after: self.fence.committed }
        }
    }

    fn next_order(&mut self) -> Order {
        self.next_seq += 1;
        Order { seq: self.next_seq, seen: self.max_record_position() }
    }

    fn max_record_position(&self) -> u64 {
        self.meta
            .iter()
            .filter_map(|m| match m {
                Placement::Record(RecordPlacement { position_seq: Some(p), .. }) => Some(*p),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// Classifies a block appended by the live reducer.
    fn classify(&mut self, block: &Block) -> Placement {
        match block {
            Block::User { .. }
            | Block::Assistant { .. }
            | Block::Thinking { .. }
            | Block::Tools { .. }
            | Block::TaskCompletionReport { .. } => Placement::Conversation,
            Block::HistoryNotice { .. } => Placement::View,
            Block::TaskCompletion { session_id, task_id, .. } => {
                let item_id = format!("legacy-task:{}:{task_id}", session_id.as_deref().unwrap_or(""));
                self.legacy_record(item_id)
            }
            Block::AgentMessage { id, .. } => self.legacy_record(format!("notification:{id}")),
            _ => {
                let anchor = self.current_anchor();
                Placement::Local { anchor, order: self.next_order() }
            }
        }
    }

    /// A record from an engine without presentation records: anchored by this
    /// client when it arrived.
    fn legacy_record(&mut self, item_id: String) -> Placement {
        let anchor = self.current_anchor();
        Placement::Record(RecordPlacement {
            item_id,
            position_seq: None,
            revision: 0,
            relation: coda_proto::presentation::PresentationRelation::Active,
            anchor,
            order: self.next_order(),
        })
    }

    /// The index of the record with this identity.
    pub fn find_record(&self, item_id: &str) -> Option<usize> {
        self.meta.iter().position(|m| matches!(m, Placement::Record(r) if r.item_id == item_id))
    }

    /// The identities of every record shown.
    pub fn record_ids(&self) -> std::collections::HashSet<String> {
        self.meta
            .iter()
            .filter_map(|m| match m {
                Placement::Record(record) => Some(record.item_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// The placement of the record at `index`, if it is one.
    pub fn record_at(&self, index: usize) -> Option<&RecordPlacement> {
        match self.meta.get(index) {
            Some(Placement::Record(record)) => Some(record),
            _ => None,
        }
    }

    /// Adds an engine record at the current end of the conversation (before a
    /// streaming tail), or updates the one with the same identity in place.
    ///
    /// An update never moves a record, and a revision that is not newer than
    /// the one shown changes nothing.
    pub fn upsert_record(&mut self, block: Block, mut record: RecordPlacement) -> bool {
        if let Some(index) = self.find_record(&record.item_id) {
            let Some(existing) = self.record_at(index) else { return false };
            let engine_newer = match (existing.position_seq, record.position_seq) {
                (Some(_), Some(_)) => record.revision > existing.revision,
                // An engine record supersedes this client's own guess.
                (None, Some(_)) => true,
                _ => false,
            };
            if !engine_newer {
                // Same or older revision: only a resolved anchor or a changed
                // relation is taken, never content or position.
                if let Placement::Record(shown) = &mut self.meta[index] {
                    if shown.position_seq.is_some() && record.revision == shown.revision {
                        shown.anchor = record.anchor;
                        shown.relation = record.relation;
                    }
                }
                return false;
            }
            record.order = existing.order;
            self.blocks[index] = block;
            self.meta[index] = Placement::Record(record);
            self.touch_block(index);
            return true;
        }
        record.order = self.next_order();
        let index = self.blocks.len() - usize::from(self.blocks.last().is_some_and(Block::is_open));
        self.blocks.insert(index, block);
        self.meta.insert(index, Placement::Record(record));
        self.revs.insert(index, fresh_revision());
        self.touch();
        true
    }

    /// Shows a local notice immediately without hiding the streaming tail.
    pub fn push_notice(&mut self, text: String, level: NoticeLevel) {
        self.insert_before_open_tail(Block::Notice { text, level });
    }

    fn insert_before_open_tail(&mut self, block: Block) {
        let index = self.blocks.len() - usize::from(self.blocks.last().is_some_and(Block::is_open));
        let placement = self.classify(&block);
        self.blocks.insert(index, block);
        self.meta.insert(index, placement);
        self.revs.insert(index, fresh_revision());
        self.touch();
    }

    /// Shows a task card, replacing the card for the same session and task
    /// in place, or else adding it like a notice.
    pub fn upsert_task_card(&mut self, block: Block) {
        let Some(key) = block.task_card_key() else { return };
        match self.blocks.iter().position(|b| b.task_card_key().as_ref() == Some(&key)) {
            Some(index) => {
                self.blocks[index] = block;
                self.touch_block(index);
            }
            None => self.insert_before_open_tail(block),
        }
    }

    /// The expansion key of the task card at `index`: session and task id,
    /// or the engine's item id when there is one, because a restarted engine
    /// reuses task numbers and two such cards must not fold together.
    fn card_key(&self, index: usize) -> Option<(String, String)> {
        let (session, task) = self.blocks.get(index)?.task_card_key()?;
        match self.meta.get(index) {
            Some(Placement::Record(RecordPlacement { position_seq: Some(_), item_id, .. })) => {
                Some((session, item_id.clone()))
            }
            _ => Some((session, task)),
        }
    }

    pub fn is_task_card(&self, index: usize) -> bool {
        matches!(
            self.blocks.get(index),
            Some(Block::TaskCompletion { .. } | Block::TaskCompletionReport { .. })
        )
    }

    /// Toggles the task card at `index`, reporting whether it was one.
    pub fn toggle_task_card(&mut self, index: usize) -> bool {
        let Some(key) = self.card_key(index) else {
            return false;
        };
        if !self.expanded_task_cards.remove(&key) {
            self.expanded_task_cards.insert(key);
        }
        self.touch();
        true
    }

    /// The last block, marked as changed before it is handed out.
    pub fn last_mut(&mut self) -> Option<&mut Block> {
        let last = self.blocks.len().checked_sub(1)?;
        self.touch_block(last);
        self.blocks.last_mut()
    }

    /// The block at `index`, marked as changed before it is handed out.
    pub fn block_mut(&mut self, index: usize) -> Option<&mut Block> {
        if index >= self.blocks.len() {
            return None;
        }
        self.touch_block(index);
        self.blocks.get_mut(index)
    }

    /// Mutable access to every block, all marked as changed. Prefer
    /// [`Self::block_mut`], which re-renders only the block it hands out.
    #[cfg(test)]
    pub fn blocks_mut(&mut self) -> &mut [Block] {
        self.touch_all();
        &mut self.blocks
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.meta.clear();
        self.revs.clear();
        self.expanded_tool_groups.clear();
        self.tool_group_boundaries.clear();
        self.expanded_task_cards.clear();
        self.touch();
    }

    /// Replaces the conversation with the engine's authoritative version,
    /// putting every block that is not the conversation back where it
    /// belongs.
    ///
    /// The engine owns what the conversation *is*. It does not own the
    /// startup banner, the launch notices, `/help` output or a `/diff`, and
    /// the cards and notifications it does own are not model history. Each
    /// of those carries a [`Placement`] naming the conversation position it
    /// was created at. A rebuild resolves that position against `layout`
    /// and puts it back there. Anything whose position is not in the loaded
    /// conversation (an earlier history epoch, a compacted or rewound range,
    /// a page that is not loaded) goes into the historical area at the top,
    /// under [`HISTORICAL_MARKER`]. Nothing is ever re-appended after the
    /// newest content, so a refresh can neither move an old record nor make
    /// it look new.
    ///
    /// `records` is the engine's authoritative record set when it keeps one:
    /// it replaces every record shown before. With `None` (an engine
    /// without presentation records) the records already shown are kept with
    /// the anchors this client gave them.
    ///
    /// Tool-group folds are dropped with the old blocks, as [`Self::clear`]
    /// does: they are recorded by block index. Task-card expansion is keyed
    /// by session and task id and survives.
    pub fn replace_conversation(
        &mut self,
        conversation: Vec<Block>,
        layout: Option<&ConversationLayout>,
        records: Option<Vec<(Block, RecordPlacement)>>,
    ) -> RebuildStats {
        let mut conversation = conversation;
        let streaming_tail = if matches!(
            conversation.last(),
            Some(Block::Assistant { complete: false, .. } | Block::Thinking { complete: false, .. })
        ) {
            conversation.pop()
        } else {
            // Finalise a historical tool batch before client blocks obscure it.
            if let Some(last) = conversation.last_mut() {
                close_block(last);
            }
            None
        };
        let authoritative = records.is_some();
        let previous_blocks = std::mem::take(&mut self.blocks);
        let previous_meta = std::mem::take(&mut self.meta);
        let mut retained: Vec<(Block, Placement)> = previous_blocks
            .into_iter()
            .zip(previous_meta)
            .filter(|(_, placement)| match placement {
                Placement::Local { .. } => true,
                Placement::Record(_) => !authoritative,
                Placement::Conversation | Placement::View => false,
            })
            .collect();
        if let Some(records) = records {
            retained.extend(records.into_iter().map(|(block, record)| (block, Placement::Record(record))));
        }

        let length = conversation.len();
        let mut stats = RebuildStats::default();
        let mut top = Vec::new();
        let mut historical = Vec::new();
        let mut at: std::collections::BTreeMap<usize, Vec<(Block, Placement)>> = Default::default();
        for (block, placement) in retained {
            match &placement {
                Placement::Record(_) => stats.records += 1,
                _ => stats.local += 1,
            }
            match timeline::slot(&placement, layout, length) {
                Slot::Top => top.push((block, placement)),
                Slot::Historical => {
                    stats.historical += 1;
                    historical.push((block, placement));
                }
                Slot::At(index) => {
                    stats.placed += 1;
                    at.entry(index).or_default().push((block, placement));
                }
            }
        }
        let by_order = |a: &(Block, Placement), b: &(Block, Placement)| a.1.order_key().cmp(&b.1.order_key());
        top.sort_by(by_order);
        historical.sort_by(by_order);
        for items in at.values_mut() {
            items.sort_by(by_order);
        }

        let mut blocks = Vec::with_capacity(length + top.len() + historical.len() + 2);
        let mut meta = Vec::with_capacity(blocks.capacity());
        let mut emit = |block: Block, placement: Placement| {
            blocks.push(block);
            meta.push(placement);
        };
        for (block, placement) in top {
            emit(block, placement);
        }
        if !historical.is_empty() {
            emit(
                Block::HistoryNotice { text: HISTORICAL_MARKER.to_string(), level: NoticeLevel::Info },
                Placement::View,
            );
            for (block, placement) in historical {
                emit(block, placement);
            }
        }
        for (index, block) in conversation.into_iter().enumerate() {
            for (retained, placement) in at.remove(&index).unwrap_or_default() {
                emit(retained, placement);
            }
            let placement = if matches!(block, Block::HistoryNotice { .. }) {
                Placement::View
            } else {
                Placement::Conversation
            };
            emit(block, placement);
        }
        for (_, items) in at {
            for (retained, placement) in items {
                emit(retained, placement);
            }
        }
        if let Some(tail) = streaming_tail {
            emit(tail, Placement::Conversation);
        }

        self.blocks = blocks;
        self.meta = meta;
        self.revs = self.blocks.iter().map(|_| fresh_revision()).collect();
        self.expanded_tool_groups.clear();
        self.tool_group_boundaries.clear();
        self.touch();
        stats
    }

    /// The trailing block if it is still open, so streamed content can be
    /// appended to it rather than starting a new block per delta. Marked as
    /// changed when there is one; use [`Self::open_tail_ref`] to only look.
    pub fn open_tail(&mut self) -> Option<&mut Block> {
        if !self.blocks.last().is_some_and(Block::is_open) {
            return None;
        }
        self.last_mut()
    }

    /// The trailing block if it is still open, without marking it changed.
    pub fn open_tail_ref(&self) -> Option<&Block> {
        self.blocks.last().filter(|b| b.is_open())
    }

    /// Advances the live reasoning clock on an open reasoning tail, and
    /// reports whether its displayed second changed (`None` without one).
    ///
    /// The live header shows whole seconds only, so the block is marked
    /// changed only when that second moves: the clock ticks far more often
    /// than the row can change, and each tick would otherwise lay out the
    /// whole transcript again.
    pub fn tick_open_thinking(&mut self, elapsed: i64) -> Option<bool> {
        let last = self.blocks.len().checked_sub(1)?;
        let Some(Block::Thinking { elapsed_ms, complete: false, .. }) = self.blocks.get_mut(last) else {
            return None;
        };
        let changed = live_thinking_seconds(*elapsed_ms) != live_thinking_seconds(elapsed);
        *elapsed_ms = elapsed;
        if changed {
            self.touch_block(last);
        }
        Some(changed)
    }

    /// Closes any open block, used when a turn ends or is interrupted.
    ///
    /// Finalising a tool batch also resolves calls that never reported a
    /// result: a queued call becomes skipped and a running one cancelled, so
    /// an interrupted turn never leaves tools apparently still running.
    pub fn close_open(&mut self) {
        let Some(last) = self.blocks.len().checked_sub(1) else { return };
        let block = &mut self.blocks[last];
        let unsettled = matches!(block, Block::Tools { activity, .. }
            if activity.calls.iter().any(|call| !call.status.is_terminal()));
        if block.is_open() || unsettled {
            close_block(block);
            self.touch_block(last);
        }
    }

    /// Finalises every batch belonging to a turn, not just the trailing one.
    ///
    /// A turn can leave several batches open when assistant text interleaves
    /// with tool calls, and all of them end together.
    pub fn finalize_activities(&mut self, root_turn_id: Option<&str>) {
        let mut changed = Vec::new();
        for (index, block) in self.blocks.iter_mut().enumerate() {
            if let Block::Tools { activity, key, .. } = block {
                let ours = root_turn_id.is_none()
                    || key.root_turn_id.is_none()
                    || key.root_turn_id.as_deref() == root_turn_id;
                if ours && !activity.complete {
                    finalize_activity(activity);
                    changed.push(index);
                }
            }
        }
        for index in changed {
            self.touch_block(index);
        }
    }

    /// Drops queued messages that were never delivered.
    ///
    /// Anything still pending when a turn ends did not reach the model, so
    /// leaving it in the transcript would misrepresent what was sent.
    pub fn remove_pending_user(&mut self) {
        let mut old_index = 0;
        let mut new_index = 0;
        let mut expanded = std::collections::BTreeSet::new();
        let mut boundaries = std::collections::BTreeSet::new();
        let keep: Vec<bool> =
            self.blocks.iter().map(|block| !matches!(block, Block::User { pending: true, .. })).collect();
        let mut flags = keep.iter();
        self.meta.retain(|_| flags.next().copied().unwrap_or(true));
        let mut flags = keep.iter();
        self.revs.retain(|_| flags.next().copied().unwrap_or(true));
        if keep.contains(&false) {
            self.touch();
        }
        self.blocks.retain(|block| {
            if self.tool_group_boundaries.contains(&old_index) {
                boundaries.insert(new_index);
            }
            let keep = !matches!(block, Block::User { pending: true, .. });
            if keep {
                if self.expanded_tool_groups.contains(&old_index) {
                    expanded.insert(new_index);
                }
                new_index += 1;
            }
            old_index += 1;
            keep
        });
        if self.tool_group_boundaries.contains(&old_index) {
            boundaries.insert(new_index);
        }
        self.expanded_tool_groups = expanded;
        self.tool_group_boundaries = boundaries;
    }

    /// Marks queued messages as delivered by their steering queue id.
    ///
    /// Returns how many blocks were promoted.
    pub fn mark_delivered(&mut self, ids: &[String]) -> usize {
        let mut promoted = Vec::new();
        for (index, block) in self.blocks.iter_mut().enumerate() {
            if let Block::User {
                pending, queue_id, ..
            } = block
            {
                let matched = queue_id
                    .as_ref()
                    .is_some_and(|id| ids.iter().any(|candidate| candidate == id));
                if *pending && matched {
                    *pending = false;
                    promoted.push(index);
                }
            }
        }
        for &index in &promoted {
            self.touch_block(index);
        }
        promoted.len()
    }

    /// Toggles the fold on the block at `index`, reporting whether it moved.
    ///
    /// Only reasoning blocks fold today. Returning `false` for everything else
    /// lets the caller treat a click on an ordinary row as "not mine" and pass
    /// it on to selection, rather than swallowing it.
    pub fn toggle_fold(&mut self, index: usize) -> bool {
        match self.blocks.get_mut(index) {
            Some(Block::Thinking { expanded, .. }) => {
                *expanded = !*expanded;
                self.touch_block(index);
                true
            }
            _ => false,
        }
    }

    /// Whether the block at `index` can be folded at all.
    ///
    /// Asked before a click is claimed, so a click on an ordinary row still
    /// starts a selection instead of being swallowed by a fold that never
    /// happens. A reasoning block with no text is not foldable: it draws no
    /// fold marker, and toggling a state nothing renders would consume the
    /// click for nothing.
    pub fn is_foldable(&self, index: usize) -> bool {
        matches!(
            self.blocks.get(index),
            Some(Block::Thinking { text, .. }) if text.lines().any(|l| !l.trim().is_empty())
        )
    }

    pub fn is_tool_group_foldable(&self, index: usize) -> bool {
        self.tool_group_range(index).is_some()
    }

    /// Batch/root/source IDs describe engine activity, not UI turn ownership.
    /// Explicit boundaries prevent a later turn's adjacent tools joining this one.
    pub fn end_tool_group(&mut self) {
        if self.tool_group_boundaries.insert(self.blocks.len()) {
            self.touch();
        }
    }

    pub fn toggle_tool_group(&mut self, index: usize) -> bool {
        let Some(range) = self.tool_group_range(index) else { return false };
        if !self.expanded_tool_groups.remove(&range.start) {
            self.expanded_tool_groups.insert(range.start);
        }
        self.touch();
        true
    }

    fn tool_group_range(&self, index: usize) -> Option<std::ops::Range<usize>> {
        if !completed_tools(self.blocks.get(index)?) { return None; }
        let mut start = index;
        while start > 0 && !self.tool_group_boundaries.contains(&start)
            && completed_tools(&self.blocks[start - 1])
        {
            start -= 1;
        }
        let mut end = index + 1;
        while end < self.blocks.len() && !self.tool_group_boundaries.contains(&end)
            && completed_tools(&self.blocks[end])
        {
            end += 1;
        }
        Some(start..end)
    }

    /// Renders every block to rows, inserting a blank separator between them.
    pub fn render(&self, width: usize, mode: ToolDisplayMode) -> Vec<RenderLine> {
        self.render_pass(width, mode, TranscriptStyle::Plain).0
    }

    /// Renders all blocks and returns both the flat row list and a per-block
    /// start-row table.
    ///
    /// `block_starts[i]` is the index of the first row of block `i` in the
    /// returned `Vec<RenderLine>`.  Blocks that render to zero rows have a
    /// start equal to the next non-empty block's start.  A sentinel entry
    /// equal to `rows.len()` is appended so callers can use adjacent pairs for
    /// a range without bounds-checking.
    ///
    /// This is the Rust equivalent of `TranscriptLayoutIndex`'s prefix-sum
    /// array, computed in a single O(n) pass to avoid rendering blocks twice.
    pub fn render_with_block_starts(
        &self,
        width: usize,
        mode: ToolDisplayMode,
    ) -> (Vec<RenderLine>, Vec<usize>) {
        self.render_pass(width, mode, TranscriptStyle::Plain)
    }

    /// Same as [`Transcript::render_with_block_starts`], but with an explicit
    /// presentation [`TranscriptStyle`].
    ///
    /// One shared pass backs every style: `Cards` differs only in the chrome
    /// rows it inserts around a card's boundary, never in how a block itself
    /// is laid out or where its content genuinely starts — so a click, a
    /// fold, or a copy behaves exactly the same inside a card as outside one.
    pub fn render_with_block_starts_styled(
        &self,
        width: usize,
        mode: ToolDisplayMode,
        style: TranscriptStyle,
    ) -> (Vec<RenderLine>, Vec<usize>) {
        self.render_pass(width, mode, style)
    }

    fn render_pass(
        &self,
        width: usize,
        mode: ToolDisplayMode,
        style: TranscriptStyle,
    ) -> (Vec<RenderLine>, Vec<usize>) {
        debug_assert_eq!(self.revs.len(), self.blocks.len(), "revisions must stay parallel to blocks");
        let mut cache = self.cache.borrow_mut();
        cache.generation += 1;
        let generation = cache.generation;
        let pass = self.layout_pass(style, mode, |segment, rows| {
            let key = (self.revs[segment.range.start], width);
            let revs = &self.revs[segment.range.clone()];
            match cache.entries.get_mut(&key) {
                Some(entry)
                    if entry.kind == segment.kind
                        && entry.mode == mode
                        && entry.flag == segment.flag
                        && entry.revs == revs =>
                {
                    entry.used = generation;
                    rows.extend(entry.rows.iter().cloned());
                }
                _ => {
                    #[cfg(test)]
                    self.rendered.set(self.rendered.get() + 1);
                    let rendered = self.render_segment(&segment, width, mode);
                    rows.extend(rendered.iter().cloned());
                    cache.entries.insert(
                        key,
                        CacheEntry {
                            revs: revs.to_vec(),
                            mode,
                            flag: segment.flag,
                            kind: segment.kind,
                            rows: rendered,
                            used: generation,
                        },
                    );
                }
            }
        });
        // Only what the two most recent passes used survives: a frame lays
        // out at most twice (full width, then without the scrollbar column),
        // and keeping every width ever visited would grow without bound.
        cache.entries.retain(|_, entry| entry.used + 1 >= generation);
        drop(cache);
        #[cfg(test)]
        debug_assert_eq!(
            pass,
            self.render_pass_uncached(width, mode, style),
            "the render cache must never change what is drawn"
        );
        pass
    }

    /// The same pass with every segment rendered afresh.
    #[cfg(test)]
    fn render_pass_uncached(
        &self,
        width: usize,
        mode: ToolDisplayMode,
        style: TranscriptStyle,
    ) -> (Vec<RenderLine>, Vec<usize>) {
        self.layout_pass(style, mode, |segment, rows| {
            rows.extend(self.render_segment(&segment, width, mode));
        })
    }

    /// Forgets every cached segment, so the next pass renders afresh.
    ///
    /// Ctrl+L promises a real repaint; this keeps it one even for the rows.
    pub fn clear_render_cache(&self) {
        self.cache.borrow_mut().entries.clear();
    }

    /// Segments rendered by cache misses so far.
    #[cfg(test)]
    pub(crate) fn rendered_segments(&self) -> usize {
        self.rendered.get()
    }

    /// Cached render passes run so far.
    #[cfg(test)]
    pub(crate) fn render_passes(&self) -> u64 {
        self.cache.borrow().generation
    }

    /// The widths the render cache holds rows for, ascending.
    #[cfg(test)]
    fn cached_widths(&self) -> Vec<usize> {
        let widths: std::collections::BTreeSet<usize> =
            self.cache.borrow().entries.keys().map(|&(_, width)| width).collect();
        widths.into_iter().collect()
    }

    /// Renders one segment's own rows: no chrome, no separator.
    fn render_segment(&self, segment: &Segment, width: usize, mode: ToolDisplayMode) -> Vec<RenderLine> {
        let blocks = &self.blocks[segment.range.clone()];
        match segment.kind {
            SegmentKind::ToolGroup => {
                let calls = blocks.iter().filter_map(|block| {
                    if let Block::Tools { activity, .. } = block {
                        Some(activity.calls.iter())
                    } else {
                        None
                    }
                }).flatten();
                let fold = if segment.flag { glyphs::FOLD_EXPANDED } else { glyphs::FOLD_COLLAPSED };
                let mut rows = ToolSummary::from_calls(calls).render(width, Some(fold));
                if segment.flag {
                    for block in blocks {
                        rows.extend(block.render(width, ToolDisplayMode::Full));
                    }
                }
                rows
            }
            SegmentKind::TaskCard => blocks[0].render_card(width, segment.flag),
            SegmentKind::Block => blocks[0].render(width, mode),
        }
    }

    /// Walks the blocks as segments, producing the chrome, separators and
    /// block starts itself and asking `render` for each segment's own rows,
    /// so cached and uncached passes share every bit of geometry.
    fn layout_pass(
        &self,
        style: TranscriptStyle,
        mode: ToolDisplayMode,
        mut render: impl FnMut(Segment, &mut Vec<RenderLine>),
    ) -> (Vec<RenderLine>, Vec<usize>) {
        let mut rows: Vec<RenderLine> = Vec::new();
        let mut starts: Vec<usize> = Vec::with_capacity(self.blocks.len() + 1);
        // Whether a card is currently open, so the transcript's very last
        // card can be closed with spacing after the loop rather than only
        // between two cards.
        let mut card_open = false;

        let mut index = 0;
        while index < self.blocks.len() {
            let block = &self.blocks[index];
            // A card starts at each delivered user message (every `User`
            // block is delivered: a pending one is never pushed here at all,
            // see `UiState`). One blank boundary row serves both cards,
            // preserving grouping without drawing a horizontal divider.
            // Banners, session boundaries and anything before the first user
            // message are drawn plainly, never inside a card.
            if style == TranscriptStyle::Cards && matches!(block, Block::User { .. }) {
                rows.push(card_separator());
                card_open = true;
            }

            // Recorded *after* any chrome for this block, so it always
            // points at the block's true first content row — never at a
            // blank boundary pushed in front of it.
            starts.push(rows.len());
            if mode == ToolDisplayMode::Summary {
                if let Some(group) = self.tool_group_range(index) {
                    let header_row = rows.len();
                    starts.extend(std::iter::repeat(header_row).take(group.end - index - 1));
                    let flag = self.expanded_tool_groups.contains(&group.start);
                    let end = group.end;
                    render(Segment { kind: SegmentKind::ToolGroup, range: group, flag }, &mut rows);
                    rows.push(RenderLine::separator());
                    index = end;
                    continue;
                }
            }
            let segment = match self.card_key(index) {
                Some(key) => Segment {
                    kind: SegmentKind::TaskCard,
                    range: index..index + 1,
                    flag: self.expanded_task_cards.contains(&key),
                },
                None => Segment { kind: SegmentKind::Block, range: index..index + 1, flag: false },
            };
            let before = rows.len();
            render(segment, &mut rows);
            if rows.len() > before {
                rows.push(RenderLine::separator());
            }
            index += 1;
        }

        if style == TranscriptStyle::Cards && card_open {
            rows.push(card_separator());
        }

        starts.push(rows.len()); // sentinel
        (rows, starts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coda_render::tool::{CallStatus, ToolCall};

    const LONG_URL: &str = "https://example.com/docs/a/very/long/path/name?q=one%20two&lang=en#section-2";

    /// `(cell, char)` for every cell a char starts at.
    fn cells(text: &str) -> Vec<(usize, char)> {
        let mut out = Vec::new();
        let mut cell = 0;
        for ch in text.chars() {
            out.push((cell, ch));
            cell += text::width(&ch.to_string());
        }
        out
    }

    /// Every linked cell resolves to `url`, gutter cells are never linked, and
    /// the text under each link is part of the URL. Returns the concatenated
    /// linked text across rows.
    fn linked_text(rows: &[RenderLine], url: &str) -> String {
        let mut covered = String::new();
        for row in rows {
            for cell in 0..row.gutter.cells() {
                assert_eq!(row.link_at(cell), None, "gutter cell {cell} of {:?}", row.text);
            }
            let mut fragment = String::new();
            for (cell, ch) in cells(&row.text) {
                if let Some(target) = row.link_at(cell) {
                    assert_eq!(target, url, "row {:?}", row.text);
                    fragment.push(ch);
                }
            }
            assert!(url.contains(&fragment), "{fragment:?} not in the URL (row {:?})", row.text);
            covered.push_str(&fragment);
        }
        covered
    }

    fn stamped_user(text: &str) -> Block {
        Block::User { text: text.into(), timestamp: "12:34".into(), pending: false, queue_id: None }
    }

    #[test]
    fn user_message_url_links_every_wrapped_fragment_after_the_gutter() {
        let rows = stamped_user(&format!("please read {LONG_URL} today")).render(30, ToolDisplayMode::Summary);
        assert!(rows.iter().filter(|r| !r.links.is_empty()).count() >= 3, "{rows:#?}");
        assert_eq!(linked_text(&rows, LONG_URL), LONG_URL);
        assert!(rows.iter().flat_map(|r| &r.spans).any(|s| s.role == Role::Link));
        assert_eq!(rows[0].right_text.as_deref(), Some("12:34"));
    }

    /// The pre-link `render_user` row algorithm, for inputs separated by
    /// single spaces (where its char-count estimate was exact).
    fn old_user_rows(body: &str, first_budget: usize, content: usize) -> Vec<String> {
        let wrapped = text::wrap(body, first_budget);
        match wrapped.split_first() {
            Some((head, _)) if wrapped.len() > 1 => {
                let mut rows = vec![head.clone()];
                let rest: String = body.chars().skip(head.chars().count()).collect();
                rows.extend(text::wrap(rest.trim_start(), content));
                rows
            }
            _ => wrapped,
        }
    }

    #[test]
    fn user_message_rows_are_unchanged_by_source_aware_wrapping() {
        let inputs = [
            String::new(),
            "short".to_string(),
            "a few words that wrap over the narrow first row and then continue".to_string(),
            format!("see {LONG_URL} and also https://b.com/x ok"),
            "supercalifragilisticexpialidocious_and_some_more_letters word".to_string(),
            "日本語のテキスト と emoji 🚀 mixed with words here".to_string(),
        ];
        for width in [8usize, 20, 30, 50, 120] {
            for input in &inputs {
                for pending in [false, true] {
                    for stamp in ["", "12:34"] {
                        let content = width.saturating_sub(MARKER_CELLS).max(1);
                        let stamp_width = if stamp.is_empty() {
                            0
                        } else {
                            text::width(stamp) + 1 + crate::render::draw::RIGHT_TEXT_MARGIN
                        };
                        let first_budget = content.saturating_sub(stamp_width).max(1);
                        let body = if pending { format!("[pending] {input}") } else { input.clone() };
                        let expected = old_user_rows(&body, first_budget, content);
                        let actual: Vec<String> = render_user(input, stamp, pending, width)
                            .into_iter()
                            .map(|r| r.text.chars().skip(r.gutter.cells()).collect())
                            .collect();
                        assert_eq!(actual, expected, "{input:?} at {width}, pending={pending}, stamp={stamp:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn command_output_url_is_linked_without_link_colour() {
        let block = Block::CommandOutput { text: format!("docs:\n  {LONG_URL}\nend") };
        let rows = block.render(20, ToolDisplayMode::Summary);
        assert!(rows.iter().filter(|r| !r.links.is_empty()).count() >= 3);
        assert_eq!(linked_text(&rows, LONG_URL), LONG_URL);
        assert!(rows.iter().all(|r| r.role == Role::Code && r.spans.is_empty()));
    }

    #[test]
    fn agent_message_text_and_context_link_plain_urls_with_unchanged_rows() {
        let text = format!("report at {LONG_URL} ready");
        let context = format!("from {LONG_URL}");
        let block = Block::AgentMessage {
            id: "m1".into(),
            label: "nightly".into(),
            text: text.clone(),
            context: Some(context.clone()),
            source: "scheduledTask".into(),
            task_id: None,
            schedule_definition_id: None,
        };
        for width in [30usize, 50, 120] {
            let rows = block.render(width, ToolDisplayMode::Summary);
            let mut expected = text::wrap(&format!("[scheduled: nightly] {text}"), width);
            let head = expected.len();
            expected.extend(text::wrap(&context, width));
            let actual: Vec<_> = rows.iter().map(|r| r.text.clone()).collect();
            assert_eq!(actual, expected, "width {width}");
            assert_eq!(linked_text(&rows[..head], LONG_URL), LONG_URL, "text at {width}");
            assert_eq!(linked_text(&rows[head..], LONG_URL), LONG_URL, "context at {width}");
            assert!(rows[..head].iter().all(|r| r.role == Role::CalloutNote));
            assert!(rows[head..].iter().all(|r| r.role == Role::Notification));
            assert!(rows.iter().flat_map(|r| &r.spans).any(|s| s.role == Role::Link));
        }
    }

    #[test]
    fn user_message_is_sanitized_before_url_detection() {
        let url = "https://e.com/x";
        let rows = render_user("\u{1b}[31mhttps://e.com/x\u{1b}[0m", "", false, 80);
        assert_eq!(rows.len(), 1);
        let gutter = rows[0].gutter.cells();
        assert!(!rows[0].text.contains('\u{1b}'), "{:?}", rows[0].text);
        assert_eq!(rows[0].links, vec![coda_render::LinkSpan::new(gutter, gutter + url.len(), url)]);
        assert_eq!(linked_text(&rows, url), url);
    }

    #[test]
    fn user_message_rows_never_duplicate_text_after_a_space_run() {
        for width in 4usize..=24 {
            for stamp in ["", "12:34"] {
                let rows = render_user("a   b c", stamp, false, width);
                let content: String = rows
                    .iter()
                    .flat_map(|r| r.text.chars().skip(r.gutter.cells()))
                    .filter(|c| *c != ' ')
                    .collect();
                assert_eq!(content, "abc", "width {width}, stamp {stamp:?}: {rows:#?}");
            }
        }
    }

    #[test]
    fn every_content_type_resolves_the_full_url_at_several_widths() {
        let mut call = ToolCall::new("run_command", "{}");
        call.status = CallStatus::Succeeded;
        call.result = Some(format!("fetched {LONG_URL}"));
        let mut transcript = Transcript::new();
        transcript.push(stamped_user(&format!("open {LONG_URL} now")));
        transcript.push(Block::Assistant { text: format!("Read {LONG_URL}."), complete: true });
        transcript.push(Block::Tools {
            activity: ToolActivity { calls: vec![call], complete: true },
            key: ActivityKey::default(),
            calls: vec![Correlation::default()],
        });
        transcript.push(Block::CommandOutput { text: LONG_URL.into() });
        for width in [30usize, 50, 120] {
            let rows = transcript.render(width, ToolDisplayMode::Full);
            assert_eq!(linked_text(&rows, LONG_URL), LONG_URL.repeat(4), "width {width}");
        }
    }

    #[test]
    fn streamed_assistant_deltas_end_in_one_full_target() {
        let url = "https://example.com/path";
        let mut text = String::new();
        for (delta, linked) in [("go to https://exa", false), ("mple.com/pa", false), ("th done", true)] {
            text.push_str(delta);
            let rows = Block::Assistant { text: text.clone(), complete: false }
                .render(80, ToolDisplayMode::Summary);
            let targets: Vec<&str> = rows.iter().flat_map(|r| &r.links).map(|l| &*l.url).collect();
            if linked {
                assert_eq!(targets, vec![url], "{text:?}");
            } else {
                assert!(targets.is_empty(), "{text:?} -> {targets:?}");
            }
        }
        let rows = Block::Assistant { text, complete: true }.render(80, ToolDisplayMode::Summary);
        assert_eq!(linked_text(&rows, url), url);
    }

    #[test]
    fn thinking_bodies_keep_links_while_open() {
        let body = format!("checking {LONG_URL} first");
        for complete in [false, true] {
            let block = Block::Thinking {
                text: body.clone(),
                elapsed_ms: 1000,
                tokens: None,
                complete,
                expanded: true,
                done_at: None,
            };
            let rows = block.render(40, ToolDisplayMode::Summary);
            assert_eq!(linked_text(&rows, LONG_URL), LONG_URL, "complete={complete}");
        }
        let growing = Block::Thinking {
            text: "checking https://exa".into(),
            elapsed_ms: 1000,
            tokens: None,
            complete: false,
            expanded: true,
            done_at: None,
        };
        assert!(growing.render(40, ToolDisplayMode::Summary).iter().all(|r| r.links.is_empty()));
    }

    fn completed_tool(name: &str, status: CallStatus, root: &str, source: Option<&str>) -> Block {
        let mut call = ToolCall::new(name, "{}");
        call.status = status;
        call.result = Some(format!("{name} result"));
        call.is_error = status == CallStatus::Failed;
        Block::Tools {
            activity: ToolActivity { calls: vec![call], complete: true },
            key: ActivityKey { root_turn_id: Some(root.into()), activity_id: Some(name.into()) },
            calls: vec![Correlation {
                root_turn_id: Some(root.into()), source_id: source.map(str::to_owned),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn consecutive_completed_tool_runs_share_one_summary_without_mutating_blocks() {
        let mut transcript = Transcript::new();
        for name in ["read_file", "grep", "glob"] {
            transcript.push(completed_tool(name, CallStatus::Succeeded, "turn", None));
        }
        let (rows, starts) = transcript.render_with_block_starts(80, ToolDisplayMode::Summary);
        assert_eq!(rows.iter().filter(|row| row.text.contains("Ran 3 tools")).count(), 1);
        assert!(!rows.iter().any(|row| row.text.contains("Ran 1 tool")));
        assert_eq!(transcript.blocks().len(), 3);
        assert_eq!(starts.len(), 4);
        assert!(starts.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(starts[3], rows.len());
    }

    #[test]
    fn consecutive_completed_tool_runs_preserve_failed_cancelled_and_skipped_status() {
        let mut transcript = Transcript::new();
        for (name, status) in [
            ("read_file", CallStatus::Succeeded), ("grep", CallStatus::Failed),
            ("glob", CallStatus::Cancelled), ("edit", CallStatus::Skipped),
        ] {
            transcript.push(completed_tool(name, status, "turn", None));
        }
        let rows = transcript.render(120, ToolDisplayMode::Summary);
        let header = &rows[0].text;
        assert!(header.contains("Ran 4 tools"), "{header}");
        assert!(header.contains("1 failed") && header.contains("cancelled") && header.contains("1 skipped"), "{header}");
    }

    #[test]
    fn completed_tool_group_expands_results_and_collapses_from_any_member() {
        let mut transcript = Transcript::new();
        transcript.push(completed_tool("first", CallStatus::Succeeded, "turn", None));
        transcript.push(completed_tool("second", CallStatus::Failed, "turn", None));
        let collapsed = transcript.render(100, ToolDisplayMode::Summary);
        assert_eq!(collapsed.len(), 2);
        assert!(collapsed[0].text.contains(glyphs::FOLD_COLLAPSED));
        assert!(transcript.toggle_tool_group(1));
        let expanded = transcript.render(100, ToolDisplayMode::Summary);
        assert!(expanded[0].text.contains(glyphs::FOLD_EXPANDED));
        assert!(expanded.iter().any(|row| row.text.contains("first result")));
        assert!(expanded.iter().any(|row| row.text.contains("second result")));
        assert!(expanded.iter().any(|row| row.text.contains("[error]")));
        let copied = crate::selection::copy_visible_text(&expanded, 0..expanded.len());
        assert!(!copied.contains(glyphs::FOLD_EXPANDED));
        assert!(copied.contains("Ran 2 tools - 1 failed"));
        assert!(transcript.toggle_tool_group(0));
        assert_eq!(transcript.render(100, ToolDisplayMode::Summary), collapsed);
        assert_eq!(transcript.blocks().len(), 2);
    }

    #[test]
    fn running_tool_batch_stays_separate_until_it_completes() {
        let mut transcript = Transcript::new();
        transcript.push(completed_tool("first", CallStatus::Succeeded, "turn", None));
        let mut running = completed_tool("second", CallStatus::Running, "turn", None);
        if let Block::Tools { activity, .. } = &mut running { activity.complete = false; }
        transcript.push(running);
        let rows = transcript.render(100, ToolDisplayMode::Summary);
        assert!(rows.iter().any(|row| row.text.contains("Ran 1 tool")));
        assert!(rows.iter().any(|row| row.text.contains("Running 1 tool")));
        assert!(!transcript.is_tool_group_foldable(1));
        if let Block::Tools { activity, .. } = &mut transcript.blocks_mut()[1] {
            activity.complete = true;
            activity.calls[0].status = CallStatus::Succeeded;
        }
        let rows = transcript.render(100, ToolDisplayMode::Summary);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].text.contains("Ran 2 tools"));
    }

    #[test]
    fn tool_detail_modes_still_show_each_original_call() {
        let mut transcript = Transcript::new();
        transcript.push(completed_tool("first", CallStatus::Succeeded, "turn", None));
        transcript.push(completed_tool("second", CallStatus::Failed, "turn", None));
        for mode in [ToolDisplayMode::Compact, ToolDisplayMode::Full] {
            let rows = transcript.render(100, mode);
            assert!(rows.iter().any(|row| row.text.contains("first")));
            assert!(rows.iter().any(|row| row.text.contains("second")));
            assert!(!rows.iter().any(|row| row.text.contains("Ran 2")));
        }
        assert!(transcript.render(100, ToolDisplayMode::Hidden).is_empty());
    }

    #[test]
    fn completed_tool_runs_do_not_cross_turn_or_message_boundaries() {
        let boundaries = [
            user("new user"),
            Block::Assistant { text: "explanation".into(), complete: true },
            Block::Notice { text: "warning".into(), level: NoticeLevel::Warning },
            Block::Permission { tool: "edit".into(), preview: "approval".into(), decision: PermissionDecision::Pending },
            Block::Thinking { text: "reasoning".into(), elapsed_ms: 1000, tokens: None, complete: true, expanded: false, done_at: None },
        ];
        for boundary in boundaries {
            let mut transcript = Transcript::new();
            transcript.push(completed_tool("first", CallStatus::Succeeded, "turn", None));
            transcript.push(boundary);
            transcript.push(completed_tool("second", CallStatus::Succeeded, "turn", None));
            assert_eq!(transcript.render(120, ToolDisplayMode::Summary).iter()
                .filter(|row| row.text.contains("Ran 1 tool")).count(), 2);
        }
        let mut transcript = Transcript::new();
        transcript.push(completed_tool("first", CallStatus::Succeeded, "turn", None));
        transcript.end_tool_group();
        transcript.push(completed_tool("second", CallStatus::Succeeded, "other-turn", None));
        assert_eq!(transcript.render(120, ToolDisplayMode::Summary).iter()
            .filter(|row| row.text.contains("Ran 1 tool")).count(), 2);
    }

    #[test]
    fn replacing_the_conversation_keeps_this_clients_own_blocks() {
        // The engine owns the conversation; the banner, the launch notices,
        // `/help` output and a `/diff` are this client's own and are not a
        // projection of any history the engine could return. Throwing them
        // away on every resume, gap or compaction lost them for good.
        let mut transcript = Transcript::new();
        transcript.push(Block::Banner { wordmark: vec!["coda".into()], details: vec![] });
        transcript.push(Block::Notice { text: "Forked from abc".into(), level: NoticeLevel::Info });
        transcript.push(user_block("old question"));
        transcript.push(assistant_block("old answer"));
        transcript.set_fence(Fence { epoch: 0, committed: 2, turn_running: false });
        transcript.push(Block::CommandOutput { text: "/help".into() });
        transcript.push(Block::Diff { raw: "diff --git a b".into() });

        transcript.replace_conversation(
            vec![user_block("new question"), assistant_block("new answer")],
            Some(&layout(0, 2)),
            None,
        );

        let shape: Vec<&str> = transcript
            .blocks()
            .iter()
            .map(|block| match block {
                Block::Banner { .. } => "banner",
                Block::Notice { .. } => "notice",
                Block::User { text, .. } => text.as_str(),
                Block::Assistant { text, .. } => text.as_str(),
                Block::CommandOutput { .. } => "output",
                Block::Diff { .. } => "diff",
                _ => "other",
            })
            .collect();
        assert_eq!(
            shape,
            [
                "banner",
                "notice",
                "new question",
                "new answer",
                "output",
                "diff",
            ],
            "client-owned blocks must survive, with the leading ones still leading"
        );
    }

    #[test]
    fn an_empty_authoritative_conversation_still_clears_the_old_one() {
        // A rewind to the very start says the conversation is empty. Keeping
        // the previous messages because there was nothing to replace them
        // with would show a conversation the engine no longer has.
        let mut transcript = Transcript::new();
        transcript.push(Block::Banner { wordmark: vec!["coda".into()], details: vec![] });
        transcript.push(user_block("old question"));
        transcript.push(assistant_block("old answer"));

        transcript.replace_conversation(Vec::new(), Some(&layout(0, 0)), None);

        assert_eq!(transcript.len(), 1, "{:?}", transcript.blocks());
        assert!(matches!(transcript.blocks()[0], Block::Banner { .. }));
    }

    #[test]
    fn replacing_the_conversation_drops_fold_state_that_indexed_the_old_one() {
        // Group expansion and group boundaries are recorded by block index.
        // Carrying them across a replacement would fold and expand whichever
        // blocks happen to land on those indices next.
        let mut transcript = Transcript::new();
        transcript.push(completed_tool("read_file", CallStatus::Succeeded, "turn", None));
        transcript.push(completed_tool("grep", CallStatus::Succeeded, "turn", None));
        assert!(transcript.toggle_tool_group(0), "the group is foldable to begin with");
        transcript.end_tool_group();

        transcript.replace_conversation(
            vec![
                completed_tool("edit", CallStatus::Succeeded, "next", None),
                completed_tool("bash", CallStatus::Succeeded, "next", None),
            ],
            None,
            None,
        );

        let rows = transcript.render(80, ToolDisplayMode::Summary);
        assert_eq!(
            rows.iter().filter(|row| row.text.contains("Ran 2 tools")).count(),
            1,
            "a stale expansion or boundary survived the replacement: {rows:?}"
        );
    }

    #[test]
    fn replacing_the_conversation_keeps_decisions_the_engine_cannot_reconstruct() {
        // A permission outcome and a question's answer are records of what the
        // operator did *at this terminal*. `session/getHistory` describes the
        // conversation the model saw and carries neither, so a rebuild that
        // dropped them erased the only record that they ever happened — and
        // erased it precisely when a resume or a compaction made the record
        // most valuable.
        let mut transcript = Transcript::new();
        transcript.push(user_block("old question"));
        transcript.push(Block::Permission {
            tool: "run_command".into(),
            preview: "rm -rf build".into(),
            decision: PermissionDecision::Denied,
        });
        transcript.push(Block::Question {
            question: "Which branch?".into(),
            answer: Some("main".into()),
        });

        transcript.replace_conversation(vec![user_block("new question")], None, None);

        assert!(
            transcript.blocks().iter().any(|b| matches!(
                b,
                Block::Permission { decision: PermissionDecision::Denied, .. }
            )),
            "the permission decision was erased: {:?}",
            transcript.blocks()
        );
        assert!(
            transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::Question { answer: Some(a), .. } if a == "main")),
            "the answer given here was erased: {:?}",
            transcript.blocks()
        );
        assert!(
            !transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::User { text, .. } if text == "old question")),
            "the conversation itself must still be replaced: {:?}",
            transcript.blocks()
        );
    }

    /// A rebuilt conversation of `committed` one-block entries in `epoch`.
    fn layout(epoch: i64, committed: i64) -> ConversationLayout {
        ConversationLayout {
            epoch,
            committed,
            first_index: 0,
            entry_ends: (0..committed).map(|index| (index, index as usize + 1)).collect(),
            live_start: committed as usize,
        }
    }

    fn shape(transcript: &Transcript) -> Vec<String> {
        transcript
            .blocks()
            .iter()
            .map(|block| match block {
                Block::User { text, .. } | Block::Assistant { text, .. } => text.clone(),
                Block::TaskCompletion { task_id, .. } => format!("card {task_id}"),
                Block::AgentMessage { id, .. } => format!("message {id}"),
                Block::CommandOutput { text } => format!("output {text}"),
                Block::Notice { text, .. } => format!("notice {text}"),
                Block::HistoryNotice { text, .. } if text == HISTORICAL_MARKER => "earlier".into(),
                Block::HistoryNotice { text, .. } => format!("view {text}"),
                Block::Banner { .. } => "banner".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn engine_card(task: &str, position: u64, revision: u32, after: i64, title: &str) -> (Block, RecordPlacement) {
        (
            Block::TaskCompletion {
                session_id: Some("s1".into()),
                task_id: task.into(),
                status: "completed".into(),
                kind: None,
                title: Some(title.into()),
                instructions: "do it".into(),
            },
            RecordPlacement {
                item_id: format!("task:e1:{task}"),
                position_seq: Some(position),
                revision,
                relation: coda_proto::presentation::PresentationRelation::Active,
                anchor: Anchor::Entries { epoch: None, after },
                order: Order::default(),
            },
        )
    }

    /// The request's reproduction: an old completion, a newer exchange, and
    /// repeated refreshes. The card stays where it happened, exactly once.
    #[test]
    fn an_old_completion_stays_where_it_happened_across_refreshes() {
        let mut transcript = Transcript::new();
        let conversation = |n: usize| -> Vec<Block> {
            ["background check please", "started it", "unrelated work", "unrelated answer", "more", "more answer"]
                [..n]
                .iter()
                .enumerate()
                .map(|(i, text)| if i % 2 == 0 { user_block(text) } else { assistant_block(text) })
                .collect()
        };
        for committed in [2, 4, 4, 6, 6] {
            transcript.replace_conversation(
                conversation(committed),
                Some(&layout(1, committed as i64)),
                Some(vec![engine_card("t1", 1, 1, 2, "background check")]),
            );
            let shape = shape(&transcript);
            assert_eq!(&shape[..3], ["background check please", "started it", "card t1"], "{shape:?}");
            assert_eq!(shape.iter().filter(|s| s.starts_with("card")).count(), 1, "{shape:?}");
            assert_eq!(shape.len(), committed + 1);
        }
    }

    #[test]
    fn local_output_keeps_its_place_between_entries_across_refreshes() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Banner { wordmark: vec![], details: vec![] });
        transcript.replace_conversation(vec![user_block("q1"), assistant_block("a1")], Some(&layout(1, 2)), None);
        transcript.set_fence(Fence { epoch: 1, committed: 2, turn_running: false });
        transcript.push(Block::CommandOutput { text: "/status".into() });
        for _ in 0..3 {
            transcript.replace_conversation(
                vec![user_block("q1"), assistant_block("a1"), user_block("q2"), assistant_block("a2")],
                Some(&layout(1, 4)),
                None,
            );
        }
        assert_eq!(shape(&transcript), ["banner", "q1", "a1", "output /status", "q2", "a2"]);
    }

    #[test]
    fn output_from_a_running_turn_lands_at_that_turns_end_and_then_stays() {
        let mut transcript = Transcript::new();
        transcript.replace_conversation(vec![user_block("q1"), assistant_block("a1")], Some(&layout(1, 2)), None);
        transcript.set_fence(Fence { epoch: 1, committed: 2, turn_running: true });
        transcript.push(user_block("q2"));
        transcript.push(Block::Notice { text: "during".into(), level: NoticeLevel::Info });
        transcript.push(assistant_block("a2"));
        transcript.set_fence(Fence { epoch: 1, committed: 4, turn_running: false });
        for committed in [4, 6] {
            let mut blocks = vec![user_block("q1"), assistant_block("a1"), user_block("q2"), assistant_block("a2")];
            if committed == 6 {
                blocks.extend([user_block("q3"), assistant_block("a3")]);
            }
            transcript.replace_conversation(blocks, Some(&layout(1, committed)), None);
            assert_eq!(shape(&transcript)[..5], ["q1", "a1", "q2", "a2", "notice during"]);
        }
    }

    #[test]
    fn output_from_a_turn_that_compacted_itself_still_lands_at_its_end() {
        let mut transcript = Transcript::new();
        transcript.replace_conversation(vec![user_block("q1"), assistant_block("a1")], Some(&layout(1, 2)), None);
        transcript.set_fence(Fence { epoch: 1, committed: 2, turn_running: true });
        transcript.push(user_block("q2"));
        transcript.push(Block::Notice { text: "during".into(), level: NoticeLevel::Info });
        // The turn's commit rewrote history: a new epoch, a shorter history.
        transcript.set_fence(Fence { epoch: 2, committed: 3, turn_running: true });
        transcript.set_fence(Fence { epoch: 2, committed: 3, turn_running: false });
        transcript.replace_conversation(
            vec![user_block("summary"), user_block("q2"), assistant_block("a2")],
            Some(&layout(2, 3)),
            None,
        );
        assert_eq!(shape(&transcript), ["summary", "q2", "a2", "notice during"]);
    }

    #[test]
    fn an_anchor_outside_the_loaded_page_is_historical_not_fresh() {
        let mut transcript = Transcript::new();
        let mut paged = layout(2, 10);
        paged.first_index = 8;
        paged.entry_ends = vec![(8, 1), (9, 2)];
        paged.live_start = 2;
        transcript.replace_conversation(
            vec![user_block("q5"), assistant_block("a5")],
            Some(&paged),
            Some(vec![engine_card("t1", 1, 1, 3, "old")]),
        );
        assert_eq!(shape(&transcript), ["earlier", "card t1", "q5", "a5"]);
    }

    #[test]
    fn compacted_records_go_to_the_historical_area() {
        let mut transcript = Transcript::new();
        let (block, mut record) = engine_card("t1", 1, 1, 2, "old");
        record.relation = coda_proto::presentation::PresentationRelation::Compacted;
        transcript.replace_conversation(
            vec![user_block("summary"), user_block("q"), assistant_block("a")],
            Some(&layout(3, 3)),
            Some(vec![(block, record)]),
        );
        assert_eq!(shape(&transcript), ["earlier", "card t1", "summary", "q", "a"]);
    }

    #[test]
    fn an_older_revision_never_rolls_back_or_moves_a_record() {
        let mut transcript = Transcript::new();
        transcript.replace_conversation(
            vec![user_block("q1"), assistant_block("a1"), user_block("q2")],
            Some(&layout(1, 3)),
            Some(vec![engine_card("t1", 1, 2, 2, "newer")]),
        );
        let (block, record) = engine_card("t1", 1, 1, 3, "older");
        assert!(!transcript.upsert_record(block, record));
        assert_eq!(shape(&transcript), ["q1", "a1", "card t1", "q2"]);
        assert!(matches!(&transcript.blocks()[2], Block::TaskCompletion { title: Some(t), .. } if t == "newer"));
        // A newer revision updates in place.
        let (block, record) = engine_card("t1", 1, 3, 2, "newest");
        assert!(transcript.upsert_record(block, record));
        assert_eq!(shape(&transcript), ["q1", "a1", "card t1", "q2"]);
        assert!(matches!(&transcript.blocks()[2], Block::TaskCompletion { title: Some(t), .. } if t == "newest"));
    }

    #[test]
    fn identical_titles_from_different_runs_stay_distinct() {
        let mut transcript = Transcript::new();
        transcript.replace_conversation(
            vec![user_block("q1"), assistant_block("a1")],
            Some(&layout(1, 2)),
            Some(vec![engine_card("t1", 1, 1, 1, "nightly"), engine_card("t2", 2, 1, 2, "nightly")]),
        );
        assert_eq!(shape(&transcript), ["q1", "card t1", "a1", "card t2"]);
    }

    #[test]
    fn task_card_expansion_survives_a_rebuild_with_records() {
        let mut transcript = Transcript::new();
        let rebuild = |t: &mut Transcript| {
            t.replace_conversation(
                vec![user_block("q1"), assistant_block("a1")],
                Some(&layout(1, 2)),
                Some(vec![engine_card("t1", 1, 1, 1, "kept")]),
            )
        };
        rebuild(&mut transcript);
        assert!(transcript.toggle_task_card(1));
        rebuild(&mut transcript);
        let all = joined_rows(&transcript.render(60, ToolDisplayMode::Summary));
        assert!(all.contains("do it"), "the card is still expanded: {all}");
    }

    fn joined_rows(lines: &[RenderLine]) -> String {
        lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    fn texts(lines: &[RenderLine]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    fn user(text: &str) -> Block {
        Block::User {
            text: text.to_string(),
            timestamp: "09:41".to_string(),
            pending: false,
            queue_id: None,
        }
    }

    #[test]
    fn renders_a_user_message_with_its_marker_and_timestamp() {
        let rows = user("hello").render(80, ToolDisplayMode::Summary);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, " \u{276F} hello");
        assert_eq!(rows[0].right_text.as_deref(), Some("09:41"));
        assert_eq!(rows[0].role, Role::User);
    }

    #[test]
    fn user_rows_fill_the_width_with_their_background() {
        let rows = user("hello").render(80, ToolDisplayMode::Summary);
        assert!(rows[0].fill_width);
        assert_eq!(rows[0].background, Some(Role::UserBackground));
    }

    #[test]
    fn only_the_first_user_row_carries_the_timestamp() {
        let long = "word ".repeat(40);
        let rows = Block::User {
            text: long,
            timestamp: "09:41".to_string(),
            pending: false,
            queue_id: None,
        }
        .render(30, ToolDisplayMode::Summary);

        assert!(rows.len() > 1);
        assert!(rows[0].right_text.is_some());
        assert!(rows[1..].iter().all(|r| r.right_text.is_none()));
    }

    #[test]
    fn notices_and_texts_of_the_person_keep_their_line_breaks() {
        let rows = |block: Block, width| {
            block.render(width, ToolDisplayMode::Summary).into_iter().map(|row| row.text.trim_end().to_owned()).collect::<Vec<_>>()
        };
        let notice = |text: &str| Block::Notice { text: text.into(), level: NoticeLevel::Info };
        assert_eq!(rows(notice("remote: online\nName: Normal\n\nend of it"), 40), ["remote: online", "Name: Normal", "", "end of it"]);
        assert_eq!(rows(notice("one two\nthree"), 5), ["one", "two", "three"]);
        assert_eq!(rows(notice(""), 40).len(), 1);
        assert_eq!(rows(user("fix it\r\n\nand then https://a.example/x\n"), 40), [
            format!("{}fix it", glyphs::PROMPT_PADDED), String::new(), format!("{}and then https://a.example/x", glyphs::PROMPT_CONTINUATION),
        ]);
        let linked = user("fix it\nsee https://a.example/x").render(60, ToolDisplayMode::Summary);
        assert_eq!(linked[1].links.len(), 1, "{linked:?}");
        let question = Block::Question { question: "Which?\nred or blue".into(), answer: Some("red".into()) };
        assert_eq!(rows(question, 40)[0], "Which?");
    }

    #[test]
    fn a_pending_user_message_is_prefixed_and_dimmed() {
        let rows = Block::User {
            text: "later".to_string(),
            timestamp: String::new(),
            pending: true,
            queue_id: None,
        }
        .render(80, ToolDisplayMode::Summary);

        assert!(rows[0].text.contains("[pending] later"));
        assert_eq!(rows[0].role, Role::PendingUser);
    }

    #[test]
    fn renders_an_in_progress_assistant_block_with_the_active_marker() {
        let rows = Block::Assistant {
            text: "hi".to_string(),
            complete: false,
        }
        .render(80, ToolDisplayMode::Summary);
        assert_eq!(rows[0].gutter, Gutter::AgentActive);
    }

    #[test]
    fn renders_a_finished_assistant_block_with_the_complete_marker() {
        let rows = Block::Assistant {
            text: "hi".to_string(),
            complete: true,
        }
        .render(80, ToolDisplayMode::Summary);
        assert_eq!(rows[0].gutter, Gutter::AgentComplete);
    }

    #[test]
    fn assistant_text_is_rendered_as_markdown() {
        let rows = Block::Assistant {
            text: "# Title\n\n- item".to_string(),
            complete: true,
        }
        .render(80, ToolDisplayMode::Summary);

        assert!(rows.iter().any(|r| r.role == Role::Heading));
        assert!(rows.iter().any(|r| r.text.contains('\u{2022}')));
    }

    #[test]
    fn assistant_tables_keep_the_grid_inside_the_transcript_gutter() {
        let rows = Block::Assistant {
            text: "| A | B |\n|---|---|\n| one | two |".to_string(),
            complete: true,
        }
        .render(13 + MARKER_CELLS, ToolDisplayMode::Summary);

        assert_eq!(
            texts(&rows),
            vec![
                " ● ┌─────┬─────┐",
                "   │  A  │  B  │",
                "   ├─────┼─────┤",
                "   │ one │ two │",
                "   └─────┴─────┘",
            ],
        );
        assert_eq!(rows[0].gutter, Gutter::AgentComplete);
        assert!(rows[1..].iter().all(|row| row.gutter == Gutter::Continuation));
        assert!(rows.iter().all(|row| text::width(&row.text) == 13 + MARKER_CELLS));
    }

    #[test]
    fn wrapped_assistant_rows_use_the_continuation_gutter() {
        let rows = Block::Assistant {
            text: "alpha beta gamma delta epsilon zeta".to_string(),
            complete: true,
        }
        .render(20, ToolDisplayMode::Summary);

        assert_eq!(rows[0].gutter, Gutter::AgentComplete);
        assert!(rows[1..].iter().all(|r| r.gutter == Gutter::Continuation));
    }

    #[test]
    fn a_collapsed_thinking_block_previews_its_last_line() {
        let rows = texts(
            &Block::Thinking {
                text: "first thought\nsecond thought\nwhere it got to".to_string(),
                elapsed_ms: 3000,
                tokens: Some(120),
                complete: false,
                expanded: false,
                done_at: None,
            }
            .render(80, ToolDisplayMode::Summary),
        );

        // The header, then one line of preview -- the last, because that is
        // where the model actually got to.
        assert_eq!(rows.len(), 2, "expected a header and one preview: {rows:?}");
        assert!(rows[0].contains("Thinking... 3s · 120 tok"));
        assert!(rows[1].contains("where it got to"));
        assert!(!rows.iter().any(|r| r.contains("first thought")));
    }

    #[test]
    fn live_thinking_formats_seconds_then_minutes_and_seconds() {
        for (elapsed_ms, expected) in [
            (0, "0s"),
            (999, "0s"),
            (1000, "1s"),
            (59_999, "59s"),
            (60_000, "1:00"),
            (65_000, "1:05"),
            (3_661_000, "61:01"),
        ] {
            for expanded in [false, true] {
                let rows = Block::Thinking {
                    text: "reasoning".into(),
                    elapsed_ms,
                    tokens: None,
                    complete: false,
                    expanded,
                    done_at: None,
                }
                .render(80, ToolDisplayMode::Summary);
                assert!(rows[0].text.ends_with(&format!("Thinking... {expected}")), "{rows:?}");
            }
        }
    }

    #[test]
    fn a_collapsed_thinking_block_offers_to_open_and_an_open_one_to_close() {
        let block = |expanded| Block::Thinking {
            text: "reasoning".to_string(),
            elapsed_ms: 1000,
            tokens: None,
            complete: true,
            expanded,
            done_at: None,
        };

        let collapsed = texts(&block(false).render(80, ToolDisplayMode::Summary));
        assert!(
            collapsed[0].contains(glyphs::FOLD_COLLAPSED),
            "a foldable block that does not say so is a feature nobody finds: {collapsed:?}"
        );

        let open = texts(&block(true).render(80, ToolDisplayMode::Summary));
        assert!(open[0].contains(glyphs::FOLD_EXPANDED), "{open:?}");
    }

    #[test]
    fn an_expanded_thinking_block_shows_everything() {
        let body = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let rows = texts(
            &Block::Thinking {
                text: body,
                elapsed_ms: 1000,
                tokens: None,
                complete: true,
                expanded: true,
                done_at: None,
            }
            .render(80, ToolDisplayMode::Summary),
        );

        assert!(rows.iter().any(|r| r.contains("line 1")));
        assert!(rows.iter().any(|r| r.contains("line 10")));
    }

    #[test]
    fn a_hidden_thinking_block_renders_nothing_at_all() {
        // Hidden means hidden: the fold does not override an explicit request
        // to see none of this.
        let rows = Block::Thinking {
            text: "reasoning".to_string(),
            elapsed_ms: 1000,
            tokens: None,
            complete: true,
            expanded: true,
            done_at: None,
        }
        .render(80, ToolDisplayMode::Hidden);
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn finished_thinking_reports_its_duration() {
        let rows = Block::Thinking {
            text: String::new(),
            elapsed_ms: 4500,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: None,
        }
        .render(80, ToolDisplayMode::Summary);
        assert!(rows[0].text.contains("Thought for 5s"));
    }

    #[test]
    fn finished_thinking_appends_the_frozen_done_time_when_known() {
        let rows = Block::Thinking {
            text: String::new(),
            elapsed_ms: 4500,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: Some("09:41".to_string()),
        }
        .render(80, ToolDisplayMode::Summary);
        assert!(
            rows[0].text.contains("Thought for 5s · done 09:41"),
            "{:?}",
            rows[0].text
        );
    }

    #[test]
    fn finished_thinking_omits_the_done_time_when_it_is_unknown() {
        let rows = Block::Thinking {
            text: String::new(),
            elapsed_ms: 4500,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: None,
        }
        .render(80, ToolDisplayMode::Summary);
        assert!(!rows[0].text.contains("done"), "{:?}", rows[0].text);
    }

    #[test]
    fn a_zero_duration_thought_can_still_show_a_known_done_time() {
        // Zero elapsed means the clock never started (encrypted reasoning),
        // not that no time passed — but the local done time is independent
        // of that measurement and can still be known.
        let rows = Block::Thinking {
            text: String::new(),
            elapsed_ms: 0,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: Some("09:41".to_string()),
        }
        .render(80, ToolDisplayMode::Summary);
        assert!(rows[0].text.contains("Thought · done 09:41"), "{:?}", rows[0].text);
    }

    #[test]
    fn thinking_shows_its_body_in_full_mode() {
        let rows = texts(
            &Block::Thinking {
                text: "the reasoning body".to_string(),
                elapsed_ms: 1000,
                tokens: None,
                complete: true,
                expanded: false,
                done_at: None,
            }
            .render(80, ToolDisplayMode::Full),
        );
        assert!(rows.iter().any(|r| r.contains("the reasoning body")));
    }

    #[test]
    fn completed_collapsed_thinking_shows_only_its_header() {
        let body = (1..=10).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        for mode in [ToolDisplayMode::Compact, ToolDisplayMode::Summary] {
            let rows = texts(
                &Block::Thinking {
                    text: body.clone(),
                    elapsed_ms: 1000,
                    tokens: None,
                    complete: true,
                    expanded: false,
                    done_at: None,
                }
                .render(80, mode),
            );

            assert_eq!(
                rows,
                vec![format!(" {} Thought for 1s", glyphs::FOLD_COLLAPSED)]
            );
        }
    }

    #[test]
    fn completed_expanded_thinking_has_a_continuous_rule() {
        let rows = Block::Thinking {
            text: "first paragraph with enough words to wrap\n\nsecond paragraph".into(),
            elapsed_ms: 1000,
            tokens: None,
            complete: true,
            expanded: true,
            done_at: None,
        }
        .render(24, ToolDisplayMode::Summary);

        assert_eq!(rows[0].text, format!(" {} Thought for 1s", glyphs::FOLD_EXPANDED));
        assert!(rows.len() > 4, "expected wrapping and a paragraph break: {rows:?}");
        assert!(rows[1..].iter().all(|row| row.text.starts_with("\u{2502} ")));
        assert!(rows.iter().all(|row| text::width(&row.text) <= 24));
        assert!(rows.iter().any(|row| row.text.trim_end() == "\u{2502}"));
    }

    #[test]
    fn thinking_headers_are_one_inset_marker_that_never_enters_a_copy() {
        // The same disclosure header a tool summary draws: exactly one left
        // space, one marker, no second icon, and the marker column excluded
        // from what a copy takes.
        for complete in [false, true] {
            for (body, expected) in [("", " "), ("reasoning", glyphs::FOLD_COLLAPSED)] {
                let rows = Block::Thinking {
                    text: body.into(),
                    elapsed_ms: 1000,
                    tokens: None,
                    complete,
                    expanded: false,
                    done_at: None,
                }
                .render(60, ToolDisplayMode::Summary);
                assert_eq!(
                    rows[0].text.chars().take(3).collect::<String>(),
                    format!(" {expected} "),
                    "{:?}",
                    rows[0].text
                );
                assert_eq!(rows[0].content_start(), MARKER_CELLS);
                assert!(
                    !rows[0].text.contains(Gutter::AgentActive.prefix().trim()),
                    "the header must not carry a second icon: {:?}",
                    rows[0].text
                );
            }
        }
    }

    #[test]
    fn copying_a_reasoning_block_takes_the_words_and_not_the_chevron() {
        // The header's marker column is decoration: it draws with the row and
        // pasting it into an editor is never what was meant.
        for complete in [false, true] {
            let rows = Block::Thinking {
                text: "the reasoning body".into(),
                elapsed_ms: 1000,
                tokens: None,
                complete,
                expanded: true,
                done_at: None,
            }
            .render(60, ToolDisplayMode::Summary);
            let copied = crate::selection::copy_visible_text(&rows, 0..rows.len());
            assert!(
                !copied.contains(glyphs::FOLD_EXPANDED) && !copied.contains(glyphs::FOLD_COLLAPSED),
                "the fold marker was pasted: {copied:?}"
            );
            assert!(copied.starts_with("Th"), "the headline was clipped: {copied:?}");
            assert!(copied.contains("the reasoning body"), "{copied:?}");
        }
    }

    #[test]
    fn a_narrow_terminal_still_draws_a_thinking_header_it_can_fit() {        for width in [1, 2, 3, 4, 10] {
            let rows = Block::Thinking {
                text: "reasoning".into(),
                elapsed_ms: 1000,
                tokens: None,
                complete: false,
                expanded: false,
                done_at: None,
            }
            .render(width, ToolDisplayMode::Summary);
            assert!(rows.iter().all(|row| text::width(&row.text) <= width), "{rows:?}");
        }
    }

    #[test]
    fn completed_thinking_omits_the_rule_when_no_text_would_fit() {
        for width in [1, 2, 3] {
            let rows = Block::Thinking {
                text: "reasoning".into(),
                elapsed_ms: 1000,
                tokens: None,
                complete: true,
                expanded: true,
                done_at: None,
            }
            .render(width, ToolDisplayMode::Summary);

            assert!(rows.iter().all(|row| text::width(&row.text) <= width));
            let body: String = rows.iter()
                .filter(|row| row.role == Role::ThinkingBody)
                .map(|row| row.text.trim_start_matches("\u{2502} "))
                .collect();
            assert_eq!(body, "reasoning");
        }
    }

    #[test]
    fn renders_a_permission_decision() {
        for (decision, expected, role) in [
            (PermissionDecision::Allowed, "→ allowed", Role::PermissionApproved),
            (PermissionDecision::Denied, "→ denied", Role::Permission),
        ] {
            let rows = Block::Permission {
                tool: "run_command".to_string(),
                preview: "rm -rf /".to_string(),
                decision,
            }
            .render(80, ToolDisplayMode::Summary);
            assert!(rows[0].text.contains(expected));
            assert_eq!(rows[0].role, role);
        }
    }

    #[test]
    fn a_pending_permission_has_no_outcome_suffix() {
        let rows = Block::Permission {
            tool: "edit".to_string(),
            preview: "a.rs".to_string(),
            decision: PermissionDecision::Pending,
        }
        .render(80, ToolDisplayMode::Summary);
        assert_eq!(rows[0].text, "edit a.rs");
        assert_eq!(rows[0].role, Role::Question);
    }

    #[test]
    fn renders_a_question_with_its_answer() {
        let rows = Block::Question {
            question: "Which one?".to_string(),
            answer: Some("the first".to_string()),
        }
        .render(80, ToolDisplayMode::Summary);
        assert_eq!(rows[0].text, "Which one? → the first");
    }

    #[test]
    fn renders_notices_at_their_severity() {
        for (level, role) in [
            (NoticeLevel::Info, Role::Notification),
            (NoticeLevel::Warning, Role::Warning),
            (NoticeLevel::Error, Role::Error),
        ] {
            let rows = Block::Notice {
                text: "something".to_string(),
                level,
            }
            .render(80, ToolDisplayMode::Summary);
            assert_eq!(rows[0].role, role);
        }
    }

    #[test]
    fn command_output_is_sanitized_and_not_word_wrapped() {
        let rows = texts(
            &Block::CommandOutput {
                text: "\u{1b}[31mred\u{1b}[0m\n  indented".to_string(),
            }
            .render(80, ToolDisplayMode::Summary),
        );
        assert_eq!(rows, vec!["red", "  indented"]);
    }

    #[test]
    fn open_blocks_are_recognised() {
        assert!(Block::Assistant {
            text: String::new(),
            complete: false
        }
        .is_open());
        assert!(!Block::Assistant {
            text: String::new(),
            complete: true
        }
        .is_open());
        assert!(!user("x").is_open());
    }

    #[test]
    fn open_tail_only_returns_a_streaming_block() {
        let mut transcript = Transcript::new();
        transcript.push(user("hello"));
        assert!(transcript.open_tail().is_none());

        transcript.push(Block::Assistant {
            text: "hi".to_string(),
            complete: false,
        });
        assert!(transcript.open_tail().is_some());
    }

    #[test]
    fn closing_marks_the_trailing_block_complete() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Assistant {
            text: "hi".to_string(),
            complete: false,
        });
        transcript.close_open();
        assert!(transcript.open_tail().is_none());
    }

    #[test]
    fn closing_completes_an_open_tool_batch() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Tools {
            activity: ToolActivity {
                calls: vec![ToolCall::new("read_file", "{}")],
                complete: false,
            },
            key: ActivityKey::default(),
            calls: Vec::new(),
        });
        transcript.close_open();

        let Some(Block::Tools { activity, .. }) = transcript.blocks().last() else {
            panic!("expected a tool block");
        };
        assert!(activity.complete);
    }

    #[test]
    fn a_separator_follows_every_rendered_block() {
        let mut transcript = Transcript::new();
        transcript.push(user("one"));
        transcript.push(Block::Assistant {
            text: "two".to_string(),
            complete: true,
        });

        let rows = transcript.render(80, ToolDisplayMode::Summary);
        assert!(rows[1].is_separator);
        assert!(rows.last().unwrap().is_separator);
    }

    #[test]
    fn a_block_that_renders_nothing_gets_no_separator() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Tools {
            activity: ToolActivity {
                calls: vec![ToolCall::new("read_file", "{}")],
                complete: true,
            },
            key: ActivityKey::default(),
            calls: Vec::new(),
        });
        assert!(transcript
            .render(80, ToolDisplayMode::Hidden)
            .is_empty());
    }

    #[test]
    fn no_rendered_row_exceeds_the_viewport() {
        let mut transcript = Transcript::new();
        transcript.push(user("a reasonably long user message that will need wrapping"));
        transcript.push(Block::Assistant {
            text: "# Heading\n\nSome **body** text with `code` in it.".to_string(),
            complete: true,
        });
        transcript.push(Block::Thinking {
            text: "reasoning".to_string(),
            elapsed_ms: 1200,
            tokens: Some(40),
            complete: true,
            expanded: false,
            done_at: None,
        });
        transcript.push(Block::Tools {
            activity: ToolActivity {
                calls: vec![ToolCall {
                    status: CallStatus::Succeeded,
                    ..ToolCall::new("run_command", r#"{"command":"cargo test --all"}"#)
                }],
                complete: true,
            },
            key: ActivityKey::default(),
            calls: Vec::new(),
        });
        transcript.push(Block::Notice {
            text: "a notice that is long enough to wrap across lines".to_string(),
            level: NoticeLevel::Warning,
        });

        for width in [10usize, 20, 40, 80, 120] {
            for mode in [
                ToolDisplayMode::Full,
                ToolDisplayMode::Compact,
                ToolDisplayMode::Summary,
            ] {
                for row in transcript.render(width, mode) {
                    assert!(
                        text::width(&row.text) <= width,
                        "row {:?} exceeds width {width} in {mode:?}",
                        row.text
                    );
                }
            }
        }
    }

    #[test]
    fn a_diff_block_renders_file_path_and_change_lines() {
        let raw = "diff --git a/foo.rs b/foo.rs\n\
            --- a/foo.rs\n\
            +++ b/foo.rs\n\
            @@ -1,1 +1,1 @@\n\
            -old line\n\
            +new line\n";
        let rows = Block::Diff { raw: raw.to_string() }.render(80, ToolDisplayMode::Summary);
        assert!(
            rows.iter().any(|r| r.text.contains("foo.rs")),
            "expected filename in rows: {:?}",
            rows.iter().map(|r| &r.text).collect::<Vec<_>>()
        );
        assert!(rows.iter().any(|r| r.text.contains("old line")));
        assert!(rows.iter().any(|r| r.text.contains("new line")));
    }

    #[test]
    fn an_empty_diff_block_says_no_changes() {
        let rows = Block::Diff { raw: String::new() }.render(80, ToolDisplayMode::Summary);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].text.contains("No changes."));
    }

    #[test]
    fn a_diff_block_with_unparseable_non_empty_content_renders_flat_lines() {
        // Input that has no recognisable diff structure (no @@ hunks) must not
        // show "No changes." — the content should still be visible.
        let raw = "-old line\n+new line\n";
        let rows = Block::Diff { raw: raw.to_string() }.render(80, ToolDisplayMode::Summary);
        assert!(!rows.is_empty(), "expected at least one row");
        assert!(
            rows.iter().any(|r| r.text.contains("old line") || r.text.contains("new line")),
            "raw content should be visible; rows: {:?}",
            rows.iter().map(|r| &r.text).collect::<Vec<_>>()
        );
        // Must not claim "no changes" when there IS content.
        assert!(!rows.iter().any(|r| r.text.contains("No changes.")));
    }

    #[test]
    fn a_diff_block_is_never_open() {
        assert!(!Block::Diff { raw: String::new() }.is_open());
    }

    #[test]
    fn render_with_block_starts_matches_render_rows() {
        let mut transcript = Transcript::new();
        transcript.push(user("hello"));
        transcript.push(Block::Assistant {
            text: "world".to_string(),
            complete: true,
        });
        let width = 80;
        let mode = ToolDisplayMode::Summary;

        let expected_rows = transcript.render(width, mode);
        let (rows, starts) = transcript.render_with_block_starts(width, mode);

        assert_eq!(rows.len(), expected_rows.len(), "row counts must match");
        // starts has one sentinel past the end
        assert_eq!(starts.len(), transcript.len() + 1);
    }

    #[test]
    fn block_starts_sentinel_equals_total_row_count() {
        let mut transcript = Transcript::new();
        transcript.push(user("a"));
        transcript.push(Block::Assistant { text: "b".to_string(), complete: true });
        let (rows, starts) = transcript.render_with_block_starts(80, ToolDisplayMode::Summary);
        assert_eq!(*starts.last().unwrap(), rows.len());
    }

    #[test]
    fn block_starts_are_strictly_increasing_for_non_empty_blocks() {
        let mut transcript = Transcript::new();
        for i in 0..5 {
            transcript.push(Block::Notice {
                text: format!("notice {i}"),
                level: NoticeLevel::Info,
            });
        }
        let (_, starts) = transcript.render_with_block_starts(80, ToolDisplayMode::Summary);
        let content_starts: Vec<usize> = starts[..5].to_vec();
        for window in content_starts.windows(2) {
            assert!(
                window[0] < window[1],
                "block starts must be strictly increasing: {content_starts:?}"
            );
        }
    }

    #[test]
    fn reasoning_with_no_body_offers_no_fold_and_claims_no_duration() {
        // Encrypted reasoning arrives as a signature with empty text, and the
        // clock only runs from the first delta -- so there are none and the
        // elapsed time is zero. Showing "Thought for 0s" would invent a
        // measurement, and a fold marker would promise a body that is not
        // there.
        let rows = texts(
            &Block::Thinking {
                text: String::new(),
                elapsed_ms: 0,
                tokens: None,
                complete: true,
                expanded: false,
                done_at: None,
            }
            .render(80, ToolDisplayMode::Summary),
        );

        assert_eq!(rows.len(), 1, "nothing to preview: {rows:?}");
        assert!(rows[0].contains("Thought"), "{rows:?}");
        assert!(!rows[0].contains("0s"), "invented a duration: {rows:?}");
        assert!(
            !rows[0].contains(glyphs::FOLD_COLLAPSED)
                && !rows[0].contains(glyphs::FOLD_EXPANDED),
            "offered a fold with nothing behind it: {rows:?}"
        );
    }

    #[test]
    fn a_bodyless_reasoning_block_cannot_be_folded() {
        // The click path must agree with what is drawn, or a click is
        // swallowed toggling a state nothing renders.
        let mut transcript = Transcript::new();
        transcript.push(Block::Thinking {
            text: "   \n\n  ".to_string(),
            elapsed_ms: 0,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: None,
        });
        assert!(!transcript.is_foldable(0));

        transcript.push(Block::Thinking {
            text: "actual reasoning".to_string(),
            elapsed_ms: 1000,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: None,
        });
        assert!(transcript.is_foldable(1));
    }

    // -- Cards presentation (C) ----------------------------------------------

    fn user_block(text: &str) -> Block {
        Block::User {
            text: text.to_string(),
            timestamp: String::new(),
            pending: false,
            queue_id: None,
        }
    }

    fn assistant_block(text: &str) -> Block {
        Block::Assistant { text: text.to_string(), complete: true }
    }

    #[test]
    fn plain_style_is_unchanged_by_the_shared_pass() {
        // Regression guard: the refactor into one shared pass must not
        // change a single row Plain already produced.
        let mut transcript = Transcript::new();
        transcript.push(user_block("hello"));
        transcript.push(assistant_block("hi there"));

        let via_render = transcript.render(80, ToolDisplayMode::Summary);
        let (via_starts, starts) = transcript.render_with_block_starts(80, ToolDisplayMode::Summary);
        let (via_styled, starts_styled) = transcript.render_with_block_starts_styled(
            80,
            ToolDisplayMode::Summary,
            TranscriptStyle::Plain,
        );

        assert_eq!(via_render, via_starts);
        assert_eq!(via_starts, via_styled);
        assert_eq!(starts, starts_styled);
        assert!(via_render.iter().all(|r| !r.is_chrome), "Plain must insert no chrome at all");
    }

    #[test]
    fn cards_style_opens_a_border_at_each_delivered_user_message() {
        let mut transcript = Transcript::new();
        transcript.push(user_block("first"));
        transcript.push(assistant_block("reply one"));
        transcript.push(user_block("second"));
        transcript.push(assistant_block("reply two"));

        let (rows, _) =
            transcript.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);

        let chrome_count = rows.iter().filter(|r| r.is_chrome).count();
        // One opening border per card (2 user messages) plus one closing
        // border after the whole transcript's last card.
        assert_eq!(chrome_count, 3, "{rows:?}");
    }

    #[test]
    fn cards_style_keeps_banners_and_pre_first_user_content_outside_any_card() {
        let mut transcript = Transcript::new();
        transcript.push(Block::Banner { wordmark: vec!["CODA".into()], details: vec!["v0".into()] });
        transcript.push(Block::Notice { text: "connected".into(), level: NoticeLevel::Info });
        transcript.push(user_block("hello"));

        let (rows, starts) =
            transcript.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);

        // No chrome before the single border that opens the first card.
        let user_start = starts[2];
        assert!(
            rows[..user_start - 1].iter().all(|r| !r.is_chrome),
            "a border must not appear before the first delivered user message: {rows:?}"
        );
        assert!(
            rows[user_start - 1].is_chrome,
            "expected exactly one border directly before the user message: {rows:?}"
        );
        // Exactly one border: opening the one card, plus its closing one.
        assert_eq!(rows.iter().filter(|r| r.is_chrome).count(), 2);
    }

    #[test]
    fn cards_style_block_starts_point_at_true_content_not_at_a_border() {
        let mut transcript = Transcript::new();
        transcript.push(user_block("hello"));
        transcript.push(assistant_block("hi"));

        let (rows, starts) =
            transcript.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);

        for (i, &start) in starts.iter().enumerate().take(transcript.len()) {
            if let Some(row) = rows.get(start) {
                assert!(
                    !row.is_chrome,
                    "block {i}'s recorded start ({start}) points at a chrome row: {rows:?}"
                );
            }
        }
        // The very first row is the card's border, not the user block's own
        // content — its start must be the row right after it.
        assert!(rows[0].is_chrome);
        assert_eq!(starts[0], 1);
    }

    #[test]
    fn cards_style_reasoning_folds_still_work_exactly_as_in_plain_style() {
        // No whole-card collapse is required, and existing per-block folds
        // must be untouched: only chrome is added around blocks, nothing
        // about a block's own rows or fold state changes.
        let mut transcript = Transcript::new();
        transcript.push(user_block("hello"));
        transcript.push(Block::Thinking {
            text: "some reasoning here".into(),
            elapsed_ms: 1000,
            tokens: None,
            complete: true,
            expanded: false,
            done_at: None,
        });
        assert!(transcript.is_foldable(1));
        transcript.toggle_fold(1);
        assert!(matches!(transcript.blocks()[1], Block::Thinking { expanded: true, .. }));

        let (rows, _) =
            transcript.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);
        assert!(rows.iter().any(|r| r.text.contains("some reasoning here")), "{rows:?}");
    }

    #[test]
    fn cards_style_chrome_rows_are_excluded_from_a_full_copy_including_cjk_content() {
        use crate::selection::copy_visible_text;

        let mut transcript = Transcript::new();
        transcript.push(user_block("こんにちは世界"));
        transcript.push(assistant_block("plain reply"));

        let (rows, _) =
            transcript.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);
        let copied = copy_visible_text(&rows, 0..rows.len());

        assert!(!copied.contains(glyphs::RULE), "a card border leaked into the copy: {copied:?}");
        assert!(copied.contains("こんにちは世界"), "{copied:?}");
        assert!(copied.contains("plain reply"), "{copied:?}");
    }

    #[test]
    fn a_card_boundary_is_blank_at_every_width() {
        for width in [1usize, 10, 40, 120] {
            let mut transcript = Transcript::new();
            transcript.push(user_block("hi"));
            let (rows, _) = transcript.render_with_block_starts_styled(
                width,
                ToolDisplayMode::Summary,
                TranscriptStyle::Cards,
            );
            let boundary = rows.iter().find(|r| r.is_chrome).expect("a card boundary");
            assert!(boundary.text.is_empty());
        }
    }

    mod task_cards {
        use super::*;
        use crate::selection::copy_visible_text;

        fn card(title: Option<&str>, instructions: &str) -> Block {
            Block::TaskCompletion {
                session_id: Some("s1".into()),
                task_id: "task-00000007".into(),
                status: "completed".into(),
                kind: Some("subagent".into()),
                title: title.map(str::to_owned),
                instructions: instructions.into(),
            }
        }

        fn with_id(mut block: Block, id: &str) -> Block {
            if let Block::TaskCompletion { task_id, .. } = &mut block {
                *task_id = id.into();
            }
            block
        }

        fn joined(rows: &[RenderLine]) -> String {
            rows.iter().map(|r| r.text.clone()).collect::<Vec<_>>().join("\n")
        }

        #[test]
        fn a_report_without_a_card_is_one_row_at_any_width_and_expands_to_the_original() {
            let frame = "[task-completed] taskId=task-0001 (job): done\n<task_output>\nstatus: completed\n\
                         last output:\nsynthetic output line 1\n</task_output>";
            let report = Block::TaskCompletionReport {
                key: "task:engine-a:task-0001".into(),
                task_id: Some("task-0001".into()),
                text: frame.into(),
            };
            for w in [1usize, 5, 12, 30, 80, 200] {
                let rows = report.render_card(w, false);
                assert_eq!(rows.len(), 1, "w={w}");
                assert!(text::width(&rows[0].text) <= w, "w={w}: {:?}", rows[0].text);
                assert!(report.render_card(w, true).iter().all(|r| text::width(&r.text) <= w), "w={w}");
            }
            let header = &report.render_card(80, false)[0].text;
            assert!(header.contains("no card") && header.contains("[task-0001]"), "{header}");
            assert!(!header.contains("synthetic output"), "the output is not shown collapsed");
            assert!(joined(&report.render_card(80, true)).contains("synthetic output line 1"));

            let mut t = Transcript::new();
            t.push(Block::User { text: "go".into(), timestamp: String::new(), pending: false, queue_id: None });
            t.push(report.clone());
            assert!(t.is_task_card(1));
            assert_eq!(t.render(80, ToolDisplayMode::Summary).iter().filter(|r| r.text.contains("synthetic")).count(), 0);
            assert!(t.toggle_task_card(1));
            assert!(t.render(80, ToolDisplayMode::Summary).iter().any(|r| r.text.contains("synthetic output line 1")));
        }

        #[test]
        fn titled_card_with_long_multiline_prompt_is_one_collapsed_row() {
            let prompt = "Line one of a very long prompt\n".repeat(50);
            let rows = card(Some("Review authentication flow"), &prompt).render_card(80, false);
            assert_eq!(rows.len(), 1);
            let text = &rows[0].text;
            assert!(text.contains("Task completed: Review authentication flow"), "{text}");
            assert!(text.contains("[task-00000007]"), "{text}");
            assert!(text.contains(glyphs::FOLD_COLLAPSED), "{text}");
            assert!(!text.contains("Line one"));
        }

        #[test]
        fn narrow_widths_keep_status_and_id_and_never_exceed_width() {
            let c = card(Some("界界界 Review authentication flow with a long title"), "p");
            for w in [1usize, 5, 12, 20, 30, 44, 60] {
                let rows = c.render_card(w, false);
                assert_eq!(rows.len(), 1, "w={w}");
                assert!(text::width(&rows[0].text) <= w, "w={w}: {:?}", rows[0].text);
                let expanded = c.render_card(w, true);
                assert!(expanded.iter().all(|r| text::width(&r.text) <= w), "w={w}");
            }
            let r30 = &c.render_card(30, false)[0].text;
            assert!(r30.contains("completed") && r30.contains("task-00000007"), "{r30}");
            let r44 = &c.render_card(44, false)[0].text;
            assert!(r44.contains('…') && r44.contains("[task-00000007]"), "{r44}");
            assert!(r44.contains("Task completed: 界"), "{r44}");
        }

        #[test]
        fn expanded_card_shows_labelled_full_instructions() {
            let rows = card(Some("Review auth"), "step one\nstep two").render_card(60, true);
            assert!(rows[0].text.contains(glyphs::FOLD_EXPANDED), "{:?}", rows[0].text);
            let texts: Vec<_> = rows.iter().map(|r| r.text.trim().to_owned()).collect();
            assert!(texts.contains(&"Instructions".to_owned()), "{texts:?}");
            assert!(texts.contains(&"step one".to_owned()) && texts.contains(&"step two".to_owned()));
            let empty = card(Some("Review auth"), "").render_card(60, true);
            assert!(joined(&empty).contains("(no instructions recorded)"));
        }

        #[test]
        fn legacy_card_is_at_most_three_rows_with_ellipsis() {
            let long = "word ".repeat(200);
            let rows = card(None, &long).render_card(40, false);
            assert_eq!(rows.len(), 3);
            assert!(rows[0].text.contains("Task completed") && rows[0].text.contains("[task-00000007]"));
            assert!(rows[2].text.trim_end().ends_with('…'), "{:?}", rows[2].text);
            assert!(rows.iter().all(|r| text::width(&r.text) <= 40));
            let short = card(None, "fix it").render_card(40, false);
            assert_eq!(short.len(), 2);
            assert!(!short[1].text.contains('…'));
            assert!(card(None, &long).render_card(40, true).len() > 3);
            assert_eq!(card(None, "  ").render_card(40, false).len(), 1);
        }

        #[test]
        fn a_short_title_is_kept_whenever_the_full_header_fits() {
            // " ▸ " + "Task completed: T  [task-00000007]" = 3 + 34 cells.
            let row = &card(Some("T"), "p").render_card(37, false)[0].text;
            assert!(row.contains("Task completed: T  [task-00000007]"), "{row}");
        }

        #[test]
        fn statuses_are_explicit_words() {
            for s in ["completed", "failed", "stopped"] {
                let mut c = card(Some("T"), "p");
                if let Block::TaskCompletion { status, .. } = &mut c {
                    *status = s.into();
                }
                let rows = c.render_card(60, false);
                assert!(rows[0].text.contains(&format!("Task {s}: T")), "{:?}", rows[0].text);
                let role = if s == "failed" { Role::Error } else { Role::Notification };
                assert_eq!(rows[0].role, role);
            }
        }

        #[test]
        fn wide_glyphs_and_unbroken_words_wrap_within_width() {
            let instructions = format!("界界界界界界界界界界界界 🙂🙂🙂🙂🙂🙂🙂\n{}", "x".repeat(90));
            for titled in [Some("T"), None] {
                for expanded in [false, true] {
                    let rows = card(titled, &instructions).render_card(20, expanded);
                    for row in &rows {
                        assert!(text::width(&row.text) <= 20, "{:?}", row.text);
                    }
                }
            }
            let rows = card(Some("T"), &instructions).render_card(20, true);
            let xs: usize = rows.iter().map(|r| r.text.matches('x').count()).sum();
            assert_eq!(xs, 90, "the unbroken word is split, not dropped");
        }

        #[test]
        fn expansion_is_keyed_by_session_and_task_and_survives_rebuilds() {
            let mut t = Transcript::new();
            t.push(card(Some("Same title"), "first"));
            t.push(with_id(card(Some("Same title"), "second"), "task-00000008"));
            assert!(t.is_task_card(0) && t.is_task_card(1));
            assert!(t.toggle_task_card(0));
            t.replace_conversation(vec![Block::Assistant { text: "hi".into(), complete: true }], None, None);
            let all = joined(&t.render(60, ToolDisplayMode::Summary));
            assert!(all.contains("first"), "first card stays expanded after rehydration: {all}");
            assert!(!all.contains("second"), "the other card with the same title stays collapsed");
            t.clear();
            t.push(card(Some("Same title"), "first"));
            assert!(!joined(&t.render(60, ToolDisplayMode::Summary)).contains("first"));
        }

        #[test]
        fn the_same_task_id_in_another_session_is_a_distinct_card() {
            let mut t = Transcript::new();
            t.upsert_task_card(card(Some("A"), "from s1"));
            let mut other = card(Some("B"), "from s2");
            if let Block::TaskCompletion { session_id, .. } = &mut other {
                *session_id = Some("s2".into());
            }
            t.upsert_task_card(other);
            assert_eq!(t.len(), 2);
            assert!(t.toggle_task_card(1));
            let all = joined(&t.render(60, ToolDisplayMode::Summary));
            assert!(all.contains("from s2") && !all.contains("from s1"), "{all}");
        }

        #[test]
        fn upsert_replaces_in_place_and_parks_before_an_open_tail() {
            let mut t = Transcript::new();
            t.push(Block::Notice { text: "before".into(), level: NoticeLevel::Info });
            t.upsert_task_card(card(Some("Old"), "p"));
            t.push(Block::Notice { text: "after".into(), level: NoticeLevel::Info });
            t.upsert_task_card(card(Some("New"), "p"));
            assert_eq!(t.len(), 3);
            assert!(matches!(&t.blocks()[1], Block::TaskCompletion { title: Some(t), .. } if t == "New"));

            t.push(Block::Assistant { text: "stream".into(), complete: false });
            t.upsert_task_card(with_id(card(Some("Other"), "p"), "task-9"));
            assert!(t.blocks().last().is_some_and(Block::is_open));
            assert!(t.is_task_card(t.len() - 2));
            assert!(!t.is_task_card(0) && !t.toggle_task_card(0));
        }

        #[test]
        fn copying_a_collapsed_card_excludes_marker_and_hidden_instructions() {
            let rows = card(Some("Review auth"), "secret details").render_card(60, false);
            let copied = copy_visible_text(&rows, 0..rows.len());
            assert!(!copied.contains("secret"), "{copied}");
            assert!(!copied.contains(glyphs::FOLD_COLLAPSED), "{copied}");
            assert!(copied.contains("Task completed: Review auth"), "{copied}");
        }
    }
}

#[cfg(test)]
mod render_cache_tests {
    use super::*;
    use coda_render::tool::ToolCall;

    fn user(text: &str, pending: bool, queue_id: Option<&str>) -> Block {
        Block::User {
            text: text.into(),
            timestamp: "09:41".into(),
            pending,
            queue_id: queue_id.map(str::to_owned),
        }
    }

    fn tools(name: &str, root: &str) -> Block {
        let mut call = ToolCall::new(name, "{\"path\":\"src/main.rs\"}");
        call.status = CallStatus::Succeeded;
        call.result = Some(format!("{name} result\nsecond line"));
        Block::Tools {
            activity: ToolActivity { calls: vec![call], complete: true },
            key: ActivityKey { root_turn_id: Some(root.into()), activity_id: Some(name.into()) },
            calls: vec![Correlation { root_turn_id: Some(root.into()), ..Default::default() }],
        }
    }

    fn running_tools(name: &str, root: &str) -> Block {
        let mut block = tools(name, root);
        if let Block::Tools { activity, .. } = &mut block {
            activity.complete = false;
            activity.calls[0].status = CallStatus::Running;
            activity.calls[0].result = None;
        }
        block
    }

    fn task_card(task_id: &str) -> Block {
        Block::TaskCompletion {
            session_id: Some("s1".into()),
            task_id: task_id.into(),
            status: "completed".into(),
            kind: None,
            title: Some(format!("Task {task_id}")),
            instructions: "Do the thing\nand then the other thing".into(),
        }
    }

    fn markdown() -> String {
        "## Heading\n\nSome prose that is long enough to wrap across a narrow viewport, twice over \
         so the width matters.\n\n| A | B |\n|---|---|\n| one | two |\n\n```rust\nfn main() {}\n```\n\n\
         See [docs](https://example.com/a/very/long/path/that/wraps)."
            .into()
    }

    fn thinking(complete: bool) -> Block {
        Block::Thinking {
            text: "First thought.\nSecond thought.".into(),
            elapsed_ms: 2500,
            tokens: Some(12),
            complete,
            expanded: false,
            done_at: complete.then(|| "09:42".into()),
        }
    }

    /// Index 0 user, 1 thinking, 2..=4 a completed tool group, 5 assistant,
    /// 6 notice, 7 task card, 8 delivered-to-be user, 9 open assistant tail.
    fn varied() -> Transcript {
        let mut t = Transcript::new();
        t.push(user("hello", false, None));
        t.push(thinking(true));
        t.push(tools("read_file", "turn-1"));
        t.push(tools("grep", "turn-1"));
        t.push(tools("glob", "turn-1"));
        t.push(Block::Assistant { text: markdown(), complete: true });
        t.push(Block::Notice { text: "a notice".into(), level: NoticeLevel::Warning });
        t.upsert_task_card(task_card("t1"));
        t.push(user("queued", true, Some("q1")));
        t.push(Block::Assistant { text: "streaming ".into(), complete: false });
        t
    }

    const MODES: [ToolDisplayMode; 3] =
        [ToolDisplayMode::Summary, ToolDisplayMode::Full, ToolDisplayMode::Compact];

    fn assert_agrees(t: &Transcript, mode: ToolDisplayMode, label: &str) {
        for width in [80, 79] {
            let cached = t.render_with_block_starts_styled(width, mode, TranscriptStyle::Cards);
            let uncached = t.render_pass_uncached(width, mode, TranscriptStyle::Cards);
            assert_eq!(cached.0, uncached.0, "rows differ after {label} ({mode:?}, width {width})");
            assert_eq!(cached.1, uncached.1, "starts differ after {label} ({mode:?}, width {width})");
        }
    }

    type Step = (&'static str, fn(&mut Transcript));

    fn steps() -> Vec<Step> {
        vec![
            ("open_tail delta", |t| {
                if let Some(Block::Assistant { text, .. }) = t.open_tail() {
                    text.push_str("more tokens");
                }
            }),
            ("toggle_fold", |t| assert!(t.toggle_fold(1))),
            ("toggle_tool_group", |t| assert!(t.toggle_tool_group(3))),
            ("toggle_task_card", |t| assert!(t.toggle_task_card(7))),
            ("block_mut", |t| {
                if let Some(Block::Tools { activity, .. }) = t.block_mut(3) {
                    activity.calls[0].result = Some("changed result".into());
                }
            }),
            ("end_tool_group", |t| t.end_tool_group()),
            ("close_open", |t| t.close_open()),
            ("push after boundary", |t| t.push(tools("after_boundary", "turn-1"))),
            ("mark_delivered", |t| assert_eq!(t.mark_delivered(&["q1".into()]), 1)),
            ("push pending user", |t| t.push(user("never sent", true, Some("q2")))),
            ("remove_pending_user", |t| t.remove_pending_user()),
            ("open running tools", |t| t.push(running_tools("bash", "turn-2"))),
            ("push_notice before open tail", |t| t.push_notice("parked".into(), NoticeLevel::Info)),
            ("upsert_task_card insert", |t| t.upsert_task_card(task_card("t2"))),
            ("upsert_task_card replace", |t| {
                let mut card = task_card("t2");
                if let Block::TaskCompletion { status, .. } = &mut card {
                    *status = "failed".into();
                }
                t.upsert_task_card(card);
            }),
            ("upsert_record insert", |t| {
                let record = RecordPlacement {
                    item_id: "record-1".into(),
                    position_seq: Some(1),
                    revision: 1,
                    relation: coda_proto::presentation::PresentationRelation::Active,
                    anchor: Anchor::Start,
                    order: Order { seq: 0, seen: 0 },
                };
                assert!(t.upsert_record(task_card("t3"), record));
            }),
            ("finalize_activities", |t| t.finalize_activities(None)),
            ("last_mut", |t| {
                if let Some(Block::Tools { activity, .. }) = t.last_mut() {
                    activity.calls[0].result = Some("late".into());
                }
            }),
            ("blocks_mut", |t| {
                if let Some(Block::Assistant { text, .. }) = t.blocks_mut().get_mut(5) {
                    text.push_str("\n\nappended paragraph");
                }
            }),
            ("replace_conversation", |t| {
                t.replace_conversation(
                    vec![user("q", false, None), tools("a", "r"), tools("b", "r"),
                        Block::Assistant { text: markdown(), complete: true }],
                    None,
                    None,
                );
            }),
            ("toggle after replace", |t| {
                let tools = t.blocks().iter().position(|b| matches!(b, Block::Tools { .. }));
                assert!(t.toggle_tool_group(tools.expect("a rebuilt tool batch")));
            }),
            ("clear", |t| t.clear()),
            ("push after clear", |t| t.push(Block::Assistant { text: markdown(), complete: true })),
        ]
    }

    #[test]
    fn revision_changes_for_every_render_affecting_mutation() {
        let mut t = varied();
        for (label, step) in steps() {
            let before = t.revision();
            step(&mut t);
            assert_ne!(t.revision(), before, "{label} must change the revision");
        }

        let mut t = varied();
        let before = t.revision();
        let _ = t.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);
        let _ = (t.blocks(), t.len(), t.placements(), t.is_foldable(1), t.open_tail_ref());
        // The fence only resolves anchors: nothing it changes is drawn.
        t.set_fence(Fence { turn_running: false, ..Fence::default() });
        assert_eq!(t.revision(), before, "reads and the fence leave the revision alone");

        // Refused mutations change nothing on screen either.
        assert!(!t.toggle_fold(0) && !t.toggle_tool_group(0) && !t.toggle_task_card(0));
        assert_eq!(t.mark_delivered(&["unknown".into()]), 0);
        assert_eq!(t.revision(), before, "no-op mutations leave the revision alone");
    }

    #[test]
    fn a_fresh_transcript_never_shares_a_revision_with_a_mutated_one() {
        let mut t = Transcript::new();
        t.push(user("hello", false, None));
        assert_ne!(t.revision(), Transcript::default().revision());
    }

    #[test]
    fn cached_render_matches_uncached_after_each_mutation() {
        for mode in MODES {
            let mut t = varied();
            assert_agrees(&t, mode, "building");
            assert_agrees(&t, mode, "an identical pass");
            for (label, step) in steps() {
                step(&mut t);
                assert_agrees(&t, mode, label);
            }
        }
    }

    #[test]
    fn unchanged_segments_are_not_rerendered() {
        let mut t = varied();
        let render = |t: &Transcript| {
            let before = t.rendered_segments();
            t.render_with_block_starts_styled(80, ToolDisplayMode::Summary, TranscriptStyle::Cards);
            t.rendered_segments() - before
        };
        assert!(render(&t) > 0, "a cold pass renders");
        assert_eq!(render(&t), 0, "an identical pass renders nothing");

        if let Some(Block::Assistant { text, .. }) = t.open_tail() {
            text.push_str("delta");
        }
        assert_eq!(render(&t), 1, "a streamed delta re-renders only the tail");

        assert!(t.toggle_tool_group(3));
        assert_eq!(render(&t), 1, "a group toggle re-renders only that group");

        assert!(t.toggle_fold(1));
        assert_eq!(render(&t), 1, "a fold re-renders only that block");
    }

    #[test]
    fn cache_retains_only_the_two_most_recent_widths() {
        let t = varied();
        let pass = |width| {
            t.render_with_block_starts_styled(width, ToolDisplayMode::Summary, TranscriptStyle::Cards);
        };
        for width in [80, 79, 78, 77, 76] {
            pass(width);
        }
        assert_eq!(t.cached_widths(), vec![76, 77]);
        let before = t.rendered_segments();
        pass(77);
        pass(76);
        assert_eq!(t.rendered_segments(), before, "the two most recent widths are hits");
        pass(80);
        assert!(t.rendered_segments() > before, "an evicted width renders again");
        assert_eq!(t.cached_widths(), vec![76, 80]);
    }
}
