//! Concrete browsers built on the shared [`crate::overlay::Browser`].
//!
//! Each function maps a wire result onto columns and rows. Column widths and
//! footer hints mirror the C# overlays so the layout is familiar.

use chrono::{DateTime, Utc};
use coda_proto::history::SessionSummaryDto;
use coda_proto::messages::{
    ScheduledTask, WireHook, WireModel, WireSkill,
};
use coda_proto::plugins::PluginStatus;

use crate::config::McpServer;
use coda_proto::responses::TaskListResult;
use crate::detail::DetailFormat;
use crate::overlay::{Browser, Column, Item};

/// Status glyphs shared across browsers.
mod glyph {
    /// Enabled, running, or otherwise healthy.
    pub const ACTIVE: &str = crate::render::glyphs::DOT;       // ●
    /// Disabled or idle.
    pub const INACTIVE: &str = crate::render::glyphs::DOT_HOLLOW; // ○
    /// Failed or blocked.
    pub const BLOCKED: &str = crate::render::glyphs::CROSS;    // ✗
    /// Neither active nor failed.
    pub const OTHER: &str = crate::render::glyphs::SQUARE;     // ■
    /// The current selection, e.g. the active model.
    pub const CURRENT: &str = crate::render::glyphs::CHECK;    // ✓
}

/// Formats a context window as a compact token count, e.g. `200K`.
pub(crate) fn context_size(limit: Option<i64>) -> String {
    match limit {
        Some(limit) if limit >= 1_000_000 => format!("{}M", limit / 1_000_000),
        Some(limit) if limit >= 1_000 => format!("{}K", limit / 1_000),
        Some(limit) => limit.to_string(),
        None => String::new(),
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn effort_cell(model: &WireModel) -> String {
    let current = model.effort.as_deref().unwrap_or("auto");
    if model.reasoning_levels.is_empty() {
        return model.effort.clone().unwrap_or_else(|| "-".into());
    }
    format!("{} {current} {}", crate::render::glyphs::ARROW_LEFT, crate::render::glyphs::ARROW_RIGHT)
}

/// The model picker.
///
/// The provider's friendly name is what a person actually chooses by, so it
/// leads; the canonical id is kept alongside it because two providers' rows
/// can share a display name while meaning different models, and because it is
/// what effort adjustments and the saved preference are keyed by. Both are
/// filterable and both are shown — nothing here is inferred from the id when
/// a name is missing, [`WireModel::label`] already falls back to it.
pub fn models(models: &[WireModel], current: Option<&str>, source: &str) -> Browser {
    let mut browser = Browser::new(
        format!("Models — {} models — {source}", models.len()),
        vec![
            Column::new("", 9),
            Column::new("name", 34),
            Column::new("id", 30),
            Column::new("context", 7),
            Column::new("effort", 12),
        ],
    )
    .with_footer("↑/↓ k/j move · Left/Right save effort · Enter select model · e effort picker · t context tier · r reload · / filter · Esc q close")
    .with_extra_keys(&['e', 't'])
    .without_detail();

    browser.set_items(
        models
            .iter()
            .map(|model| {
                let is_current = current.is_some_and(|id| id == model.id);
                Item::new(
                    &model.id,
                    vec![
                        if is_current { format!("{} current", glyph::CURRENT) } else { " ".into() },
                        crate::state::ModelLabelCache::display_label(model),
                        model.id.clone(),
                        context_size(model.context_limit),
                        effort_cell(model),
                    ],
                ).with_current(is_current)
            })
            .collect(),
    );
    if let Some(current) = current {
        browser.select_by_id(current);
    }
    browser
}

/// The scheduled-task browser.
///
/// The `runs` and `until` columns exist because a bounded schedule's remaining
/// budget and deadline are the two things an operator actually needs to decide
/// whether to intervene. An unbounded schedule leaves them blank rather than
/// rendering a placeholder that would imply a limit it does not have.
pub fn schedules(tasks: &[ScheduledTask]) -> Browser {
    let mut browser = Browser::new(
        format!("Schedules — {}", tasks.len()),
        vec![
            Column::new("", 1),
            Column::new("id", 14),
            Column::new("name", 16),
            Column::new("rule", 14),
            Column::new("tz", 8),
            Column::new("next run", 16),
            Column::new("state", 10),
            Column::new("runs", 8),
            Column::new("until", 20),
        ],
    )
    .with_footer("↑/↓ k/j move · d delete · n new · r reload · / filter · Esc q close")
    .with_extra_keys(&['d', 'n'])
    .without_detail();

    browser.set_items(
        tasks
            .iter()
            .map(|task| {
                let status = match task.state.as_str() {
                    "running" => glyph::ACTIVE,
                    "pending" | "retiring" => glyph::INACTIVE,
                    _ => glyph::OTHER,
                };
                Item::new(
                    &task.id,
                    vec![
                        status.to_string(),
                        task.id.clone(),
                        task.name.clone().unwrap_or_default(),
                        task.rule.clone(),
                        task.time_zone.clone().unwrap_or_default(),
                        task.next_run_utc.clone().unwrap_or_default(),
                        task.state.clone(),
                        schedule_run_budget(task),
                        schedule_deadline_or_retirement(task),
                    ],
                )
            })
            .collect(),
    );
    browser
}

/// `started/budget` for a bounded schedule, bare count once it has run at
/// least once, and empty while an unbounded schedule has never run.
fn schedule_run_budget(task: &ScheduledTask) -> String {
    match task.max_runs {
        Some(max) => format!("{}/{max}", task.runs_started),
        None if task.runs_started > 0 => task.runs_started.to_string(),
        None => String::new(),
    }
}

/// The deadline or retirement time; the adjacent state column gives the reason.
fn schedule_deadline_or_retirement(task: &ScheduledTask) -> String {
    if task.retired_reason.is_some() {
        return short_instant(task.retired_at_utc.as_deref());
    }
    match task.expires_at_utc.as_deref() {
        Some(deadline) => short_instant(Some(deadline)),
        None => String::new(),
    }
}

/// `YYYY-MM-DDTHH:MM` — enough to act on, short enough for a column.
fn short_instant(value: Option<&str>) -> String {
    value
        .map(|v| v.chars().take(16).collect::<String>())
        .unwrap_or_default()
}

/// The skill browser.
pub fn skills(skills: &[WireSkill]) -> Browser {
    let mut browser = Browser::new(
        format!("Skills — {}", skills.len()),
        vec![
            Column::new("", 1),
            Column::new("name", 24),
            Column::new("kind", 12),
            Column::new("description", 40),
        ],
    )
    .with_footer("↑/↓ k/j move · Enter detail · Space toggle · r reload · / filter · Esc q close");

    browser.set_items(
        skills
            .iter()
            .map(|skill| {
                let kind = if skill.user_invocable {
                    "invocable"
                } else {
                    "model-only"
                };
                let mut detail = vec![
                    format!("name           {}", skill.name),
                    format!("user-invocable {}", yes_no(skill.user_invocable)),
                    format!("enabled        {}", yes_no(skill.enabled)),
                ];
                if let Some(origin) = &skill.origin {
                    detail.push(format!("origin         {origin}"));
                }
                if let Some(path) = &skill.source_path {
                    detail.push(format!("path           {path}"));
                }
                if let Some(hint) = &skill.argument_hint {
                    detail.push(format!("arguments      {hint}"));
                }
                let mut sections = Vec::new();
                if let Some(description) = &skill.description {
                    detail.push(String::new());
                    sections.push((DetailFormat::Prose, vec![description.clone()]));
                }
                sections.insert(0, (DetailFormat::Field, detail));

                Item::new(
                    &skill.name,
                    vec![
                        if skill.enabled { glyph::ACTIVE } else { glyph::INACTIVE }.to_string(),
                        skill.name.clone(),
                        kind.to_string(),
                        skill.description.clone().unwrap_or_default(),
                    ],
                )
                .with_detail_sections(sections)
            })
            .collect(),
    );
    browser
}

/// The plugin browser: what is installed on the engine host, and whether the
/// running engine has it.
///
/// Every cell is the engine's or a plugin manifest's text, so each goes
/// through [`crate::render::untrusted_line`].
pub fn plugins(plugins: &[PluginStatus]) -> Browser {
    use crate::render::untrusted_line as clean;
    let mut browser = Browser::new(
        format!("Plugins — {}", plugins.len()),
        vec![
            Column::new("", 1),
            Column::new("name", 24),
            Column::new("version", 10),
            Column::new("state", 8),
            Column::new("trust", 11),
            Column::new("engine", 20),
        ],
    )
    .with_footer(
        "↑/↓ k/j move · Enter detail · Space toggle · u update · r reload · / filter · Esc q close",
    )
    .with_extra_keys(&['u']);

    browser.set_items(
        plugins
            .iter()
            .map(|plugin| {
                let status = if !plugin.pending_approval.is_empty() {
                    glyph::BLOCKED
                } else if plugin.enabled {
                    glyph::ACTIVE
                } else {
                    glyph::INACTIVE
                };
                let state = if plugin.enabled { "enabled" } else { "disabled" };
                let engine = plugin_engine_state(plugin);
                let version = clean(plugin.version.as_deref().unwrap_or_default());
                let mut detail = vec![
                    format!("name     {}", clean(&plugin.name)),
                    format!("version  {version}"),
                    format!("source   {}", clean(&plugin.source)),
                    format!("state    {state}"),
                    format!("trust    {}", clean(&plugin.trust)),
                    format!("engine   {engine}"),
                    format!("root     {}", clean(&plugin.root)),
                ];
                for component in &plugin.pending_approval {
                    detail.push(format!("pending  {}", clean(&component.label)));
                }
                for error in &plugin.errors {
                    detail.push(format!("error    {}", clean(error)));
                }
                if let Some(description) = plugin.description.as_deref() {
                    detail.push(String::new());
                    detail.push(clean(description));
                }

                Item::new(
                    &plugin.name,
                    vec![
                        status.to_string(),
                        clean(&plugin.name),
                        version,
                        state.to_string(),
                        clean(&plugin.trust),
                        engine.to_string(),
                    ],
                )
                .with_detail(detail)
            })
            .collect(),
    );
    browser
}

/// Whether the running engine has a plugin as installed.
fn plugin_engine_state(plugin: &PluginStatus) -> &'static str {
    if plugin.requires_new_engine {
        "needs /plugin reload"
    } else if plugin.loaded {
        "loaded"
    } else {
        "not loaded"
    }
}

/// The hook browser.
pub fn hooks(hooks: &[WireHook]) -> Browser {
    let mut browser = Browser::new(
        format!("Hooks — {}", hooks.len()),
        vec![
            Column::new("", 1),
            Column::new("event", 22),
            Column::new("handler", 10),
            Column::new("matcher", 16),
            Column::new("scope", 9),
        ],
    )
    .with_footer("↑/↓ k/j move · Enter detail · r reload · / filter · Esc q close");

    browser.set_items(
        hooks
            .iter()
            .map(|hook| {
                let detail = vec![
                    format!("index    {}", hook.index),
                    format!("event    {}", hook.event),
                    format!(
                        "handler  {}",
                        hook.handler_type.clone().unwrap_or_default()
                    ),
                    format!("matcher  {}", hook.matcher.clone().unwrap_or_default()),
                    format!("scope    {}", hook.scope.clone().unwrap_or_default()),
                    format!("enabled  {}", yes_no(hook.enabled)),
                ];

                Item::new(
                    hook.index.to_string(),
                    vec![
                        if hook.enabled { glyph::ACTIVE } else { glyph::INACTIVE }.to_string(),
                        hook.event.clone(),
                        hook.handler_type.clone().unwrap_or_default(),
                        hook.matcher.clone().unwrap_or_default(),
                        hook.scope.clone().unwrap_or_default(),
                    ],
                )
                .with_detail(detail)
            })
            .collect(),
    );
    browser
}

/// The MCP server browser.
///
/// Configuration comes from the local `.mcp.json` files. Live connection
/// status needs the engine, so the status column reflects configuration only.
pub fn mcp(servers: &[McpServer]) -> Browser {
    let mut browser = Browser::new(
        format!("MCP servers — {}", servers.len()),
        vec![
            Column::new("", 1),
            Column::new("name", 25),
            Column::new("transport", 9),
            Column::new("scope", 7),
            Column::new("target", 40),
        ],
    )
    .with_footer("↑/↓ k/j move · Enter detail · Space toggle · n new · e edit · d delete · r reload · Esc q close")
    .with_extra_keys(&['n', 'e', 'd']);

    browser.set_items(
        servers
            .iter()
            .map(|server| {
                let mut detail = vec![
                    format!("name       {}", server.name),
                    format!("scope      {}", server.scope.label()),
                    format!("transport  {}", server.transport),
                    format!("enabled    {}", yes_no(server.enabled)),
                ];
                if let Some(command) = &server.command {
                    detail.push(format!("command    {command}"));
                }
                if !server.args.is_empty() {
                    detail.push(format!("arguments  {}", server.args.join(" ")));
                }
                if let Some(url) = &server.url {
                    detail.push(format!("url        {url}"));
                }
                if !server.env_keys.is_empty() {
                    // Names only: values routinely hold tokens.
                    detail.push(format!("env        {}", server.env_keys.join(", ")));
                }

                Item::new(
                    &server.name,
                    vec![
                        if server.enabled { glyph::ACTIVE } else { glyph::INACTIVE }.to_string(),
                        server.name.clone(),
                        server.transport.to_string(),
                        server.scope.label().to_string(),
                        server.target(),
                    ],
                )
                .with_detail(detail)
            })
            .collect(),
    );
    browser
}

/// The MCP browser as the **engine** sees it, for a session whose files this
/// client does not own.
///
/// Read-only by construction: `mcp/list` is a read, and there is no engine
/// write API for MCP configuration — Coda never writes a remote client's
/// filesystem. So the surface renders with an explicit "managed on the engine
/// host" footer instead of offering keys that would silently edit the wrong
/// machine's files, and it is emphatically not blank.
///
/// It also shows something the local file cannot: the *runtime* status, so an
/// entry that was added after startup, or that failed to connect, is
/// distinguishable from one that is actually running.
pub fn mcp_from_engine(result: &coda_proto::mcp::McpListResult) -> Browser {
    use coda_proto::mcp::{McpConfiguredState, McpRuntimeStatus};

    let title = if result.enabled {
        format!("MCP servers (engine) — {}", result.servers.len())
    } else {
        "MCP servers (engine) — disabled for this engine".to_string()
    };
    let mut browser = Browser::new(
        title,
        vec![
            Column::new("", 1),
            Column::new("name", 25),
            Column::new("transport", 9),
            Column::new("scope", 7),
            Column::new("target", 40),
        ],
    )
    .with_footer(
        "↑/↓ k/j move · Enter detail · r reload · Esc q close · managed on the engine host",
    );

    browser.set_items(
        result
            .servers
            .iter()
            .map(|server| {
                let runtime = match (&server.runtime_status, &server.last_error) {
                    (McpRuntimeStatus::NotConnected, Some(error)) => {
                        format!("disconnected (last error: {error})")
                    }
                    (McpRuntimeStatus::Connected, _) => "connected".to_string(),
                    (McpRuntimeStatus::NotConnected, None) => "not connected".to_string(),
                    (McpRuntimeStatus::NotAttempted, _) => "not started".to_string(),
                    (McpRuntimeStatus::Unknown, _) => "unknown".to_string(),
                };
                let configured = match server.configured {
                    McpConfiguredState::Enabled => "enabled",
                    McpConfiguredState::Disabled => "disabled",
                    McpConfiguredState::Shadowed => "shadowed by a project entry",
                };
                let mut detail = vec![
                    format!("name       {}", server.name),
                    format!("scope      {}", server.scope),
                    format!("transport  {}", server.transport),
                    format!("configured {configured}"),
                    format!("runtime    {runtime}"),
                    format!("target     {}", server.target_display),
                ];
                match server.tool_count {
                    Some(count) => detail.push(format!("tools      {count}")),
                    // "Not known" is not "none"; the engine says so and this
                    // must not flatten it into a confident zero.
                    None => detail.push("tools      unknown".to_string()),
                }
                if server.configured == McpConfiguredState::Enabled
                    && server.runtime_status == McpRuntimeStatus::NotConnected
                {
                    detail.push(format!(
                        "restart    ask the agent to run restart_mcp_server for '{}'",
                        server.name
                    ));
                }
                if !server.env_var_names.is_empty() {
                    // Names only: values routinely hold tokens.
                    detail.push(format!("env        {}", server.env_var_names.join(", ")));
                }
                for reference in &server.secret_refs {
                    let resolved = match reference.resolved {
                        Some(true) => "resolved",
                        Some(false) => "unresolved",
                        // The engine deliberately performs no credential-store
                        // read here, so it reports nothing rather than a claim.
                        None => "not checked",
                    };
                    detail.push(format!("secret     {} ({resolved})", reference.name));
                }
                if let Some(auth) = &server.auth {
                    detail.extend(mcp_auth_detail(&server.name, auth, Utc::now(), &chrono::Local));
                }

                let live = server.configured == McpConfiguredState::Enabled
                    && server.runtime_status == McpRuntimeStatus::Connected;
                Item::new(
                    &server.name,
                    vec![
                        if live { glyph::ACTIVE } else { glyph::INACTIVE }.to_string(),
                        server.name.clone(),
                        server.transport.clone(),
                        server.scope.clone(),
                        server.target_display.clone(),
                    ],
                )
                .with_detail(detail)
            })
            .collect(),
    );
    browser
}

/// The detail lines describing one server's authentication, secret-free:
/// the mode, the signed-in account, when the token expires (in `zone`), and
/// the most recent failure with how to retry.
fn mcp_auth_detail<Tz: chrono::TimeZone>(
    server: &str,
    auth: &coda_proto::mcp::McpAuthStatusDto,
    now: DateTime<Utc>,
    zone: &Tz,
) -> Vec<String>
where
    Tz::Offset: std::fmt::Display,
{
    let mut parts = vec![auth.mode.clone()];
    if let Some(account) = &auth.account {
        parts.push(account.clone());
    }
    if let Some(expires) = auth.expires_at_unix.and_then(|at| DateTime::<Utc>::from_timestamp(at, 0)) {
        let local = expires.with_timezone(zone);
        let when = if (expires - now).num_hours().abs() < 24 {
            local.format("%H:%M").to_string()
        } else {
            local.format("%Y-%m-%d %H:%M").to_string()
        };
        parts.push(if expires > now { format!("expires {when}") } else { format!("expired {when}") });
    }
    let mut lines = vec![format!("auth       {}", parts.join(" · "))];
    if let Some(error) = &auth.last_error {
        lines.push(format!("auth error {error}"));
    }
    let interactive = matches!(auth.mode.as_str(), "oauth" | "entra-broker");
    let signed_out = auth.account.is_none() && auth.expires_at_unix.is_none();
    if interactive && (signed_out || auth.last_error.is_some()) {
        lines.push(format!("sign in    /mcp login {server}"));
    }
    lines
}

/// Which tasks the `/tasks` browser shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskView {
    /// Running work only — what still needs attention. The default.
    #[default]
    Active,
    /// Every task the engine still retains, finished ones included.
    History,
}

impl TaskView {
    /// The `session/listTasks` `statusFilter` this view asks for.
    pub fn status_filter(self) -> &'static str {
        match self {
            TaskView::Active => "active",
            TaskView::History => "all",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            TaskView::Active => TaskView::History,
            TaskView::History => TaskView::Active,
        }
    }
}

/// The task browser.
///
/// The engine registry is authoritative, including tasks with no output.
/// The active view also drops finished rows itself, so it stays correct
/// against an engine that predates `statusFilter` and lists everything.
pub fn tasks(result: &TaskListResult, view: TaskView) -> Browser {
    let shown: Vec<_> = result
        .tasks
        .iter()
        .filter(|task| {
            view == TaskView::History || matches!(task.status.as_str(), "running" | "suspended")
        })
        .collect();
    let (name, toggle, empty) = match view {
        TaskView::Active => ("active", "h history", "No active tasks"),
        TaskView::History => ("history", "h active", "No tasks in this session"),
    };
    let mut browser = Browser::new(
        format!("Tasks — {name} ({})", shown.len()),
        vec![
            Column::new("", 1),
            Column::new("id", 16),
            Column::new("status", 10),
            Column::new("kind", 10),
            Column::new("title", 44),
        ],
    )
    .with_footer(format!(
        "↑/↓ k/j move · Enter details · m message · b background · x stop · {toggle} · r reload · / filter · Esc q close"
    ))
    .with_empty_message(empty);

    browser.set_items(
        shown.into_iter()
            .map(|task| {
                let status = task.status.as_str();
                let glyph = match status {
                    "running" | "completed" => glyph::ACTIVE,
                    "failed" => glyph::BLOCKED,
                    "stopped" => glyph::OTHER,
                    _ => glyph::INACTIVE,
                };
                let mut detail = vec![
                    format!("id          {}", task.id),
                    format!("session     {}", result.session_id),
                    format!("status      {status}"),
                    format!("kind        {}", task.kind),
                    format!("mode        {}", task.mode),
                    format!("title       {}", task.title.as_deref().unwrap_or("(none)")),
                ];
                if let Some(parent) = &task.parent_id {
                    detail.push(format!("parent      {parent}"));
                }
                detail.push(String::new());
                detail.push("Instructions".to_string());
                let instructions = if task.description.is_empty() {
                    vec!["(none recorded)".to_string()]
                } else {
                    task.description.lines().map(str::to_string).collect()
                };
                let mut sections = vec![
                    (DetailFormat::Field, detail),
                    (DetailFormat::Prose, instructions),
                ];
                if let Some(report) = &task.report {
                    sections.push((DetailFormat::Field, vec![String::new(), "report".to_string()]));
                    sections.push((DetailFormat::Prose, report.lines().map(str::to_string).collect()));
                }
                sections.push((
                    DetailFormat::Field,
                    vec![String::new(), "output (tail)".to_string()],
                ));
                let output = if task.output_tail.is_empty() {
                    vec!["(no output yet)".to_string()]
                } else {
                    task.output_tail.lines().map(str::to_string).collect()
                };
                sections.push((DetailFormat::Preformatted, output));

                // Task ids restart per session, so the row id must include the
                // session or two rows would be indistinguishable.
                Item::new(
                    format!("{}/{}", result.session_id, task.id),
                    vec![
                        glyph.to_string(),
                        task.id.clone(),
                        status.to_string(),
                        task.kind.clone(),
                        task.title.clone().unwrap_or_else(|| {
                            // Tasks restored from older checkpoints carry no title.
                            task.description
                                .lines()
                                .map(str::trim)
                                .find(|line| !line.is_empty())
                                .unwrap_or_default()
                                .to_string()
                        }),
                    ],
                )
                .with_detail_sections(sections)
            })
            .collect(),
    );
    browser
}

/// The session picker for `/resume`.
///
/// Rows come from `session/listSessions` — the engine's own read-only view of
/// its saved transcripts — rather than from a directory this front-end reads
/// itself. Newest first, which is the order the engine lists them in; each row
/// shows a 1-based index, the session id, message count, age, and a short
/// preview of the first user message. Enter fires `Intent::Activate(id)`.
///
/// A preview the engine already capped is marked, so a shortened line is
/// distinguishable from a short message. The names have a column when a session has one.
pub fn sessions(summaries: &[SessionSummaryDto]) -> Browser {
    // Checked here too: another engine can answer.
    let name_of = |s: &SessionSummaryDto| coda_proto::session_name(s.name.as_deref()?).ok();
    let has_names = summaries.iter().any(|s| name_of(s).is_some());
    let mut columns =
        vec![Column::new("#", 3), Column::new("id", 14), Column::new("msgs", 4), Column::new("age", 8)];
    if has_names {
        columns.push(Column::new("name", 24));
    }
    columns.push(Column::new("preview", 60));
    let mut browser = Browser::new(format!("Sessions — {}", summaries.len()), columns)
    .with_footer("↑/↓ k/j move · Enter resume · / filter · Esc q close")
    .without_detail();

    browser.set_items(
        summaries
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let age = parse_created(&s.created_utc)
                    .map(format_session_age)
                    // Never invent a time: an unparseable stamp says so.
                    .unwrap_or_else(|| "unknown".to_string());
                // Cut by display cells on a grapheme boundary, never by
                // bytes: `&preview[..60]` panics the instant a preview
                // contains Cyrillic, CJK or an emoji that straddles that
                // byte, and it is the *engine's* text, so this client does
                // not get to assume it is ASCII.
                let mut preview = coda_render::text::truncate_with_ellipsis(&s.preview, 60);
                if preview == s.preview && s.preview_truncated {
                    // Nothing was cut here, but the engine already capped it.
                    preview.push('…');
                }
                let mut cells =
                    vec![(i + 1).to_string(), s.session_id.clone(), s.message_count.to_string(), age];
                if has_names {
                    cells.push(name_of(s).unwrap_or_default());
                }
                cells.push(preview);
                Item::new(&s.session_id, cells)
            })
            .collect(),
    );
    browser
}

/// Parses the RFC 3339 timestamp `session/listSessions` publishes.
fn parse_created(created_utc: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(created_utc)
        .ok()
        .map(|stamp| stamp.with_timezone(&Utc))
}

/// Formats the age of a session relative to now.
///
/// Mirrors C# `ResumeCommand.FormatAge`: "just now" / "Nm ago" / "Nh ago" / "Nd ago".
pub fn format_session_age(created_utc: DateTime<Utc>) -> String {
    let age = Utc::now() - created_utc;
    let secs = age.num_seconds().max(0);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(id: &str, name: Option<&str>, limit: Option<i64>) -> WireModel {
        serde_json::from_value(json!({
            "id": id,
            "displayName": name,
            "contextLimit": limit
        }))
        .expect("model")
    }

    #[test]
    fn a_session_preview_of_non_ascii_text_is_cut_on_a_character_boundary() {
        // The preview was sliced by *bytes*. These three previews each put a
        // multi-byte character across byte 60, so `&preview[..60]` panics —
        // taking the whole session browser, and with it `/resume`, down.
        let straddling = [
            format!("{}{}", "a".repeat(59), "🙂".repeat(10)),
            format!("{}{}", "a".repeat(58), "€".repeat(20)),
            format!("{}{}", "a".repeat(59), "é".repeat(20)),
            "привет мир, это очень длинное описание сессии для проверки границ".to_string(),
        ];
        for preview in &straddling {
            assert!(preview.len() > 60, "the case must actually be long enough");
        }
        let summaries: Vec<SessionSummaryDto> = straddling
            .iter()
            .enumerate()
            .map(|(i, preview)| SessionSummaryDto {
                session_id: format!("s{i}"),
                created_utc: "2026-09-01T10:00:00+00:00".into(),
                message_count: 4,
                preview: preview.clone(),
                preview_truncated: false,
                is_current: false,
                name: None,
            })
            .collect();

        let browser = sessions(&summaries);

        assert_eq!(browser.len(), straddling.len());
        for item in browser.items() {
            let preview = item.cells.last().expect("the preview column");
            assert!(
                coda_render::text::width(preview) <= 60,
                "the preview must still fit its column: {preview:?}"
            );
            assert!(preview.ends_with('…'), "a shortened preview must say so: {preview:?}");
        }
    }

    #[test]
    fn a_preview_the_engine_already_truncated_says_so_without_re_cutting_it() {
        let summaries = vec![SessionSummaryDto {
            session_id: "s1".into(),
            created_utc: "2026-09-01T10:00:00+00:00".into(),
            message_count: 1,
            preview: "коротко".into(),
            preview_truncated: true,
            is_current: false,
            name: None,
        }];

        let browser = sessions(&summaries);
        let preview = browser.items()[0].cells.last().expect("the preview column");
        assert!(preview.ends_with('…'), "an engine-truncated preview must say so: {preview:?}");
        assert!(preview.starts_with("коротко"), "{preview:?}");
    }

    #[test]
    fn the_session_picker_shows_a_name_when_a_session_has_one() {
        let mut summaries = vec![session_summary("s1", 2, "Fix the cart"), session_summary("s2", 2, "Hello")];
        let cells = |summaries: &[SessionSummaryDto]| sessions(summaries).items()[1].cells.clone();
        assert_eq!(cells(&summaries).len(), 5);
        summaries[0].name = Some("Release notes".into());
        assert_eq!(cells(&summaries)[4..], [String::new(), "Hello".into()]);
        summaries[1].name = Some("a\u{202e}b".into());
        assert_eq!(cells(&summaries)[4], "", "an engine's name is checked too");
        summaries[1].name = Some("Shop".into());
        assert_eq!(cells(&summaries)[4..], ["Shop".to_owned(), "Hello".into()]);
    }

    #[test]
    fn formats_context_sizes_compactly() {
        assert_eq!(context_size(Some(200_000)), "200K");
        assert_eq!(context_size(Some(1_000_000)), "1M");
        assert_eq!(context_size(Some(512)), "512");
        assert_eq!(context_size(None), "");
    }

    #[test]
    fn the_model_browser_lists_every_model() {
        let models_list = [
            model("a", Some("Model A"), Some(200_000)),
            model("b", None, None),
        ];
        let browser = models(&models_list, None, "live");

        assert_eq!(browser.len(), 2);
        assert!(browser.title().contains("2 models"));
        assert!(browser.title().contains("live"));
    }

    #[test]
    fn model_display_labels_are_bounded_without_changing_the_canonical_id() {
        let long_name = "\u{6f22}".repeat(100);
        let entry = model("canonical-model-id", Some(&long_name), None);
        let browser = models(&[entry], None, "live");
        let item = &browser.items()[0];
        assert_eq!(item.id, "canonical-model-id");
        assert!(coda_render::text::width(&item.cells[1]) <= 128);
        assert!(item.cells[1].ends_with('\u{2026}'));
        assert_eq!(item.cells[2], "canonical-model-id");
    }

    #[test]
    fn an_unprintable_model_name_falls_back_to_the_id() {
        let entry = model("canonical-model-id", Some("\u{1b}[31m\u{1b}[0m"), None);
        let browser = models(&[entry], None, "live");
        assert_eq!(browser.items()[0].cells[1], "canonical-model-id");
    }

    #[test]
    fn the_readable_name_leads_and_the_canonical_id_follows() {
        // The user's own complaint: "name of model is its ID, not its
        // readable/display name". The friendly name is what a person
        // actually picks by, so it is column 1; the id — needed to tell two
        // identically-named rows apart, and to key effort/preference saves —
        // stays visible right behind it rather than disappearing.
        let row = model("claude-opus-4-6", Some("Claude Opus 4.6"), None);
        let browser = models(&[row], None, "live");

        let cells = &browser.items()[0].cells;
        assert_eq!(cells[1], "Claude Opus 4.6", "the friendly name must lead");
        assert_eq!(cells[2], "claude-opus-4-6", "the canonical id must still be shown");
    }

    #[test]
    fn a_model_with_no_display_name_shows_its_id_in_both_columns() {
        let row = model("unnamed-model", None, None);
        let browser = models(&[row], None, "live");

        let cells = &browser.items()[0].cells;
        assert_eq!(cells[1], "unnamed-model", "a missing name falls back to the id, not a blank cell");
        assert_eq!(cells[2], "unnamed-model");
    }

    #[test]
    fn duplicate_friendly_names_still_select_and_activate_the_right_model_by_id() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        // Two different providers' models can share a display name; the row
        // identity — selection, activation, the saved preference — must stay
        // the canonical id, never the (possibly ambiguous) name.
        let models_list = [
            model("provider-a/model", Some("Assistant"), None),
            model("provider-b/model", Some("Assistant"), None),
        ];
        let mut browser = models(&models_list, Some("provider-b/model"), "live");

        assert_eq!(browser.selected_id(), Some("provider-b/model"));
        assert_eq!(browser.visible_items()[0].cells[1], "Assistant");
        assert_eq!(browser.visible_items()[1].cells[1], "Assistant");

        // Selecting the *first* row (by navigating up) and activating it must
        // resolve to the first row's own id, not the second's — proving the
        // shared label never gets confused for identity.
        browser.handle(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let intent = browser.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(intent, crate::overlay::Intent::Activate("provider-a/model".into()));
    }

    #[test]
    fn filtering_by_the_friendly_name_still_finds_duplicate_rows() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let models_list = [
            model("provider-a/model", Some("Assistant"), None),
            model("provider-b/model", Some("Assistant"), None),
            model("provider-c/model", Some("Other"), None),
        ];
        let mut browser = models(&models_list, None, "live");
        browser.handle(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in "assistant".chars() {
            browser.handle(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }

        assert_eq!(browser.len(), 2, "both same-named rows must still match");
    }

    #[test]
    fn the_model_browser_marks_the_current_model() {
        let models_list = [model("a", None, None), model("b", None, None)];
        let browser = models(&models_list, Some("b"), "live");

        let rows = browser.visible_items();
        assert_eq!(rows[0].cells[0], " ");
        assert_eq!(rows[1].cells[0], format!("{} current", glyph::CURRENT));
        assert!(rows[1].is_current);
        assert_eq!(browser.selected_id(), Some("b"));
    }

    #[test]
    fn model_effort_cell_shows_actual_value_between_arrows() {
        let mut row = model("canonical-id", Some("Display Name"), None);
        row.reasoning_levels = vec!["low".into(), "high".into()];
        row.effort = Some("high".into());
        let browser = models(&[row], Some("canonical-id"), "live");
        assert_eq!(browser.items()[0].cells[4], format!(
            "{} high {}", crate::render::glyphs::ARROW_LEFT, crate::render::glyphs::ARROW_RIGHT,
        ));
        assert!(browser.items()[0].is_current);
    }

    #[test]
    fn unknown_model_effort_does_not_advertise_adjustment_arrows() {
        let row = model("unknown", None, None);
        let browser = models(&[row], None, "catalog");
        assert!(!browser.items()[0].cells[4].contains(crate::render::glyphs::ARROW_RIGHT));
    }

    #[test]
    fn the_model_browser_activates_rather_than_opening_a_detail_pane() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut browser = models(&[model("a", None, None)], None, "live");
        let intent = browser.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(intent, crate::overlay::Intent::Activate("a".into()));
    }

    #[test]
    fn the_schedule_browser_maps_state_to_a_glyph() {
        let tasks: Vec<ScheduledTask> = serde_json::from_value(json!([
            { "id": "s1", "state": "running", "rule": "every 5m" },
            { "id": "s2", "state": "pending", "rule": "cron" },
            { "id": "s3", "state": "idle", "rule": "at" },
            { "id": "s4", "state": "retiring", "rule": "every 1h" }
        ]))
        .expect("tasks");

        let browser = schedules(&tasks);
        let rows = browser.visible_items();
        assert_eq!(rows[0].cells[0], glyph::ACTIVE);
        assert_eq!(rows[1].cells[0], glyph::INACTIVE);
        assert_eq!(rows[2].cells[0], glyph::OTHER);
        assert_eq!(
            rows[3].cells[0],
            glyph::INACTIVE,
            "a retiring schedule still has work in flight; it is not inert"
        );
    }

    /// The run budget and the deadline are what an operator needs to decide
    /// whether to intervene, so they are columns rather than buried detail.
    #[test]
    fn the_schedule_browser_shows_the_run_budget_and_deadline() {
        let tasks: Vec<ScheduledTask> = serde_json::from_value(json!([
            {
                "id": "s1", "state": "running", "rule": "every 1h",
                "maxRuns": 7, "runsStarted": 3,
                "expiresAtUtc": "2087-03-08T00:00:00+00:00"
            }
        ]))
        .expect("tasks");

        let browser = schedules(&tasks);
        let row = &browser.visible_items()[0];
        assert_eq!(row.cells[6], "running");
        assert_eq!(row.cells[7], "3/7");
        assert_eq!(row.cells[8], "2087-03-08T00:00");
    }

    /// An unbounded schedule must not grow a fake limit: the budget column is
    /// blank until it has actually run, and the deadline column stays empty.
    #[test]
    fn an_unbounded_schedule_shows_no_budget_or_deadline() {
        let tasks: Vec<ScheduledTask> =
            serde_json::from_value(json!([{ "id": "s1", "state": "idle", "rule": "every 1h" }]))
                .expect("tasks");

        let browser = schedules(&tasks);
        let row = &browser.visible_items()[0];
        assert_eq!(row.cells[7], "");
        assert_eq!(row.cells[8], "");
    }

    /// Once a schedule is settled, why it stopped is more useful than a
    /// deadline it will never reach again.
    #[test]
    fn a_retired_schedule_shows_its_state_and_full_retirement_minute() {
        let tasks: Vec<ScheduledTask> = serde_json::from_value(json!([
            {
                "id": "s1", "state": "cancelled", "rule": "every 1h",
                "expiresAtUtc": "2087-03-08T00:00:00+00:00",
                "retiredReason": "cancelled",
                "retiredAtUtc": "2087-03-02T11:30:00+00:00"
            },
            {
                "id": "s2", "state": "completed", "rule": "cron",
                "maxRuns": 7, "runsStarted": 7,
                "retiredReason": "completed",
                "retiredAtUtc": "2087-03-07T09:00:00+00:00"
            }
        ]))
        .expect("tasks");

        let browser = schedules(&tasks);
        let rows = browser.visible_items();
        assert_eq!(rows[0].cells[6], "cancelled");
        assert_eq!(rows[0].cells[8], "2087-03-02T11:30");
        assert_eq!(rows[1].cells[6], "completed");
        assert_eq!(rows[1].cells[7], "7/7");
        assert_eq!(rows[1].cells[8], "2087-03-07T09:00");
    }

    #[test]
    fn the_schedule_browser_binds_delete_and_new() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let tasks: Vec<ScheduledTask> =
            serde_json::from_value(json!([{ "id": "s1", "state": "idle" }])).expect("tasks");
        let mut browser = schedules(&tasks);

        assert_eq!(
            browser.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            crate::overlay::Intent::Key('d', Some("s1".into()))
        );
        assert_eq!(
            browser.handle(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
            crate::overlay::Intent::Key('n', Some("s1".into()))
        );
    }

    #[test]
    fn the_skill_browser_distinguishes_invocable_from_model_only() {
        let skills_list: Vec<WireSkill> = serde_json::from_value(json!([
            { "name": "pdf", "userInvocable": true, "enabled": true },
            { "name": "internal", "userInvocable": false, "enabled": true }
        ]))
        .expect("skills");

        let browser = skills(&skills_list);
        let rows = browser.visible_items();
        assert_eq!(rows[0].cells[2], "invocable");
        assert_eq!(rows[1].cells[2], "model-only");
    }

    #[test]
    fn the_skill_browser_builds_a_detail_pane() {
        let skills_list: Vec<WireSkill> = serde_json::from_value(json!([
            { "name": "pdf", "description": "PDF tools", "enabled": true, "sourcePath": "/x/SKILL.md" }
        ]))
        .expect("skills");

        let browser = skills(&skills_list);
        let detail = browser.visible_items()[0].detail.join("\n");
        assert!(detail.contains("pdf"));
        assert!(detail.contains("/x/SKILL.md"));
        assert!(detail.contains("PDF tools"));
        let item = &browser.visible_items()[0];
        assert_eq!(item.detail_formats.last(), Some(&crate::detail::DetailFormat::Prose));
        assert_eq!(item.detail_formats[0], crate::detail::DetailFormat::Field);
    }

    #[test]
    fn the_plugin_browser_shows_installed_state_and_what_needs_a_reload() {
        let plugins_list: Vec<PluginStatus> = serde_json::from_value(json!([
            { "name": "ok", "enabled": true, "trust": "notRequired", "loaded": true },
            { "name": "off", "enabled": false, "trust": "notRequired", "requiresNewEngine": true, "loaded": true },
            { "name": "gated", "enabled": true, "trust": "pending",
              "pendingApproval": [{ "label": "mcpServer:srv", "key": "k" }] },
            { "name": "evil\u{1b}[2J\u{202E}", "enabled": true, "trust": "notRequired" }
        ]))
        .expect("plugins");

        let browser = plugins(&plugins_list);
        let rows = browser.visible_items();
        assert_eq!(rows[0].cells[0], glyph::ACTIVE);
        assert_eq!(rows[0].cells[3], "enabled");
        assert_eq!(rows[0].cells[5], "loaded");
        assert_eq!(rows[1].cells[0], glyph::INACTIVE);
        assert_eq!(rows[1].cells[3], "disabled");
        assert_eq!(rows[1].cells[5], "needs /plugin reload");
        assert_eq!(
            rows[2].cells[0],
            glyph::BLOCKED,
            "a plugin waiting for approval must be visibly distinct even when enabled"
        );
        assert_eq!(rows[2].cells[5], "not loaded");
        assert_eq!(rows[3].cells[1], "evil");
        assert!(rows[3].detail.iter().all(|l| !l.contains('\u{1b}') && !l.contains('\u{202E}')));
    }

    #[test]
    fn the_hook_browser_keys_rows_by_index() {
        let hooks_list: Vec<WireHook> = serde_json::from_value(json!([
            { "index": 0, "event": "PreToolUse", "enabled": true },
            { "index": 1, "event": "PostToolUse", "enabled": false }
        ]))
        .expect("hooks");

        let browser = hooks(&hooks_list);
        assert_eq!(browser.selected_id(), Some("0"));
        assert_eq!(browser.visible_items()[1].id, "1");
    }

    #[test]
    fn the_mcp_browser_shows_scope_and_transport() {
        let servers = vec![
            McpServer {
                name: "memory".into(),
                scope: crate::config::Scope::User,
                transport: "stdio",
                command: Some("memory.exe".into()),
                args: vec![],
                url: None,
                enabled: true,
                env_raw: vec![("DATA".into(), String::new())],
                env_keys: vec!["DATA".into()],
            },
            McpServer {
                name: "remote".into(),
                scope: crate::config::Scope::Project,
                transport: "http",
                command: None,
                args: vec![],
                url: Some("https://example.com".into()),
                enabled: false,
                env_raw: vec![],
                env_keys: vec![],
            },
        ];

        let browser = mcp(&servers);
        let rows = browser.visible_items();

        assert_eq!(rows[0].cells[0], glyph::ACTIVE);
        assert_eq!(rows[0].cells[2], "stdio");
        assert_eq!(rows[0].cells[3], "user");
        assert_eq!(rows[1].cells[0], glyph::INACTIVE);
        assert_eq!(rows[1].cells[3], "project");
    }

    #[test]
    fn the_mcp_detail_lists_env_names_but_not_values() {
        let servers = vec![McpServer {
            name: "s".into(),
            scope: crate::config::Scope::User,
            transport: "stdio",
            command: Some("x".into()),
            args: vec![],
            url: None,
            enabled: true,
            env_raw: vec![("API_TOKEN".into(), "redacted".into())],
            env_keys: vec!["API_TOKEN".into()],
        }];

        let detail = mcp(&servers).visible_items()[0].detail.join("\n");
        assert!(detail.contains("API_TOKEN"), "env names should be shown");
        assert!(
            !detail.contains("secret") && !detail.contains("value"),
            "env values must never be rendered"
        );
    }

    #[test]
    fn the_task_browser_maps_outcomes_to_glyphs() {
        let mut result = task_listing("s", "completed");
        result.tasks[0].report = Some("all good".into());
        result.tasks[0].output_tail = "build output".into();
        let mut failed = result.tasks[0].clone();
        failed.id = "task-00000002".into();
        failed.status = "failed".into();
        result.tasks.push(failed);
        let browser = tasks(&result, TaskView::History);
        let rows = browser.visible_items();

        assert_eq!(rows[0].cells[0], glyph::ACTIVE);
        assert_eq!(rows[0].cells[2], "completed");
        assert_eq!(rows[0].cells[3], "subagent");
        assert_eq!(rows[0].cells[4], "build");
        assert_eq!(rows[1].cells[0], glyph::BLOCKED);
        assert_eq!(rows[1].cells[2], "failed");
        let detail = rows[0].detail.join("\n");
        assert!(detail.contains("all good"));
        assert!(detail.contains("build output"));
    }

    #[test]
    fn task_rows_are_uniquely_keyed_across_sessions() {
        // Task ids restart per session; two rows must not share an id or the
        // browser's select-by-id restore would jump between them.
        let browser = tasks(&task_listing("alpha", "running"), TaskView::Active);
        let other = tasks(&task_listing("beta", "running"), TaskView::Active);
        let rows = browser.visible_items();
        assert_ne!(rows[0].id, other.visible_items()[0].id);
        assert_eq!(rows[0].id, "alpha/task-00000001");
        // The displayed id stays short.
        assert_eq!(rows[0].cells[1], "task-00000001");
    }

    #[test]
    fn a_task_with_no_output_shows_its_authoritative_running_status() {
        let browser = tasks(&task_listing("s", "running"), TaskView::Active);
        assert_eq!(browser.visible_items()[0].cells[2], "running");
        assert!(browser.visible_items()[0].detail.join("\n").contains("no output yet"));
    }

    #[test]
    fn a_suspended_task_stays_in_the_active_view_marked_paused() {
        let browser = tasks(&task_listing("s", "suspended"), TaskView::Active);
        let rows = browser.visible_items();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cells[0], glyph::INACTIVE);
        assert_eq!(rows[0].cells[2], "suspended");
    }

    fn mixed_listing() -> TaskListResult {
        let row = |id: &str, kind: &str, status: &str, mode: &str| json!({
            "id": id, "parentId": null, "kind": kind, "description": format!("{kind} {status}"),
            "status": status, "mode": mode, "report": null, "outputTail": "",
        });
        serde_json::from_value(json!({
            "sessionId": "s",
            "tasks": [
                row("task-00000001", "shell", "running", "foreground"),
                row("task-00000002", "shell", "completed", "background"),
                row("task-00000003", "tool", "running", "foreground"),
                row("task-00000004", "subagent", "failed", "background"),
                row("task-00000005", "subagent", "running", "background"),
                row("task-00000006", "shell", "stopped", "background"),
                row("task-00000007", "shell", "running", "background"),
            ],
        })).unwrap()
    }

    #[test]
    fn the_active_view_shows_only_running_tasks_and_counts_them() {
        let browser = tasks(&mixed_listing(), TaskView::Active);
        let ids: Vec<_> = browser.visible_items().iter().map(|row| row.cells[1].clone()).collect();
        assert_eq!(ids, ["task-00000001", "task-00000003", "task-00000005", "task-00000007"],
            "foreground and background shells, tool calls and subagents stay; finished ones go");
        assert_eq!(browser.title(), "Tasks — active (4)");
        assert!(browser.footer().contains("h history"), "{}", browser.footer());
    }

    #[test]
    fn the_history_view_keeps_every_task_and_its_report() {
        let mut listing = mixed_listing();
        listing.tasks[1].report = Some("all good".into());
        let browser = tasks(&listing, TaskView::History);
        assert_eq!(browser.visible_items().len(), 7);
        assert_eq!(browser.title(), "Tasks — history (7)");
        assert!(browser.footer().contains("h active"), "{}", browser.footer());
        assert!(browser.visible_items()[1].detail.join("\n").contains("all good"));
    }

    #[test]
    fn an_empty_active_view_says_so() {
        let finished: TaskListResult = serde_json::from_value(json!({
            "sessionId": "s",
            "tasks": [{ "id": "task-00000001", "parentId": null, "kind": "shell",
                "description": "done", "status": "completed", "mode": "background",
                "report": null, "outputTail": "" }],
        })).unwrap();
        let browser = tasks(&finished, TaskView::Active);
        assert!(browser.is_empty());
        assert_eq!(browser.title(), "Tasks — active (0)");
        assert_eq!(browser.empty_message(), Some("No active tasks"));
        assert_eq!(tasks(&finished, TaskView::History).visible_items().len(), 1);
    }

    #[test]
    fn a_titled_task_lists_its_title_and_details_its_full_instructions() {
        let mut result = task_listing("s", "completed");
        result.tasks[0].title = Some("Review auth".into());
        result.tasks[0].description = "Check the login flow.\n\nThen the token refresh.".into();
        result.tasks[0].report = Some("all good".into());
        let browser = tasks(&result, TaskView::History);
        let row = &browser.visible_items()[0];

        assert_eq!(row.cells[4], "Review auth");
        assert!(row.detail.contains(&"title       Review auth".to_string()), "{:?}", row.detail);
        let start = row.detail.iter().position(|line| line == "Instructions").expect("Instructions section");
        assert_eq!(
            row.detail[start + 1..start + 4],
            ["Check the login flow.", "", "Then the token refresh."]
        );
        let report = row.detail.iter().position(|line| line == "report").expect("report section");
        assert!(report > start + 3);
        assert!(browser.footer().contains("Enter details"), "{}", browser.footer());
    }

    #[test]
    fn task_details_tag_instructions_and_reports_as_prose_and_output_as_preformatted() {
        use crate::detail::DetailFormat::{Field, Preformatted, Prose};
        let mut result = task_listing("s", "completed");
        result.tasks[0].description = "Check the login flow.\n\nThen the token refresh.".into();
        result.tasks[0].report = Some("all good".into());
        result.tasks[0].output_tail = "line one\nline two".into();
        let browser = tasks(&result, TaskView::History);
        let row = &browser.visible_items()[0];
        assert_eq!(row.detail_formats.len(), row.detail.len());
        let format_of = |text: &str| {
            row.detail_formats[row.detail.iter().position(|line| line == text).unwrap()]
        };
        assert_eq!(format_of("Instructions"), Field);
        assert_eq!(format_of("Check the login flow."), Prose);
        assert_eq!(format_of("Then the token refresh."), Prose);
        assert_eq!(format_of("all good"), Prose);
        assert_eq!(format_of("output (tail)"), Field);
        assert_eq!(format_of("line one"), Preformatted);
        assert_eq!(format_of("line two"), Preformatted);
        assert!(row.detail_formats[..6].iter().all(|f| *f == Field));
    }

    #[test]
    fn a_legacy_untitled_task_previews_its_first_instruction_line() {
        let mut result = task_listing("s", "completed");
        result.tasks[0].description = "\n  Build the release  \nwith all features".into();
        let browser = tasks(&result, TaskView::History);
        let row = &browser.visible_items()[0];

        assert_eq!(row.cells[4], "Build the release");
        assert!(row.detail.contains(&"title       (none)".to_string()), "{:?}", row.detail);
        let start = row.detail.iter().position(|line| line == "Instructions").expect("Instructions section");
        assert_eq!(row.detail[start + 3], "with all features");
    }

    #[test]
    fn a_task_without_instructions_says_none_recorded() {
        let mut result = task_listing("s", "completed");
        result.tasks[0].description = String::new();
        let detail = tasks(&result, TaskView::History).visible_items()[0].detail.clone();
        let start = detail.iter().position(|line| line == "Instructions").unwrap();
        assert_eq!(detail[start + 1], "(none recorded)");
    }

    fn task_listing(session: &str, status: &str) -> TaskListResult {
        serde_json::from_value(json!({
            "sessionId": session,
            "tasks": [{
                "id": "task-00000001", "parentId": null, "kind": "subagent",
                "description": "build", "status": status, "mode": "background",
                "report": null, "outputTail": "",
            }],
        })).unwrap()
    }

    #[test]
    fn every_browser_handles_an_empty_result_without_panicking() {
        assert!(models(&[], None, "live").is_empty());
        assert!(schedules(&[]).is_empty());
        assert!(skills(&[]).is_empty());
        assert!(plugins(&[]).is_empty());
        assert!(hooks(&[]).is_empty());
        assert!(mcp(&[]).is_empty());
        assert!(tasks(&TaskListResult { session_id: "s".into(), tasks: vec![] }, TaskView::Active).is_empty());
        assert!(sessions(&[]).is_empty());
    }

    #[test]
    fn sessions_browser_activates_on_enter_without_detail() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let summaries = vec![session_summary("abc123456789", 4, "hello")];
        let mut browser = sessions(&summaries);
        // Enter must fire Activate (not open a detail pane) for a no-detail browser.
        let intent = browser.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(intent, crate::overlay::Intent::Activate("abc123456789".into()));
    }

    /// A `session/listSessions` summary, as the engine publishes it.
    fn session_summary(id: &str, message_count: i64, preview: &str) -> SessionSummaryDto {
        SessionSummaryDto {
            session_id: id.into(),
            created_utc: Utc::now().to_rfc3339(),
            message_count,
            preview: preview.into(),
            preview_truncated: false,
            is_current: false,
            name: None,
        }
    }

    #[test]
    fn a_session_whose_timestamp_cannot_be_read_says_so_rather_than_inventing_one() {
        let mut summary = session_summary("abc", 1, "hi");
        summary.created_utc = "not a timestamp".into();
        let browser = sessions(&[summary]);
        assert_eq!(browser.visible_items()[0].cells[3], "unknown");
    }

    #[test]
    fn a_preview_the_engine_capped_is_marked_as_shortened() {
        let mut summary = session_summary("abc", 1, "the beginning of a long message");
        summary.preview_truncated = true;
        let browser = sessions(&[summary]);
        assert!(
            browser.visible_items()[0].cells[4].ends_with('\u{2026}'),
            "a shortened preview must be distinguishable from a short message"
        );
    }

    #[test]
    fn sessions_browser_shows_count_and_index() {
        let summaries =
            vec![session_summary("aaa", 3, "first"), session_summary("bbb", 7, "second")];
        let browser = sessions(&summaries);
        assert!(browser.title().contains("2"));
        let rows = browser.visible_items();
        // First column is the 1-based index.
        assert_eq!(rows[0].cells[0], "1");
        assert_eq!(rows[1].cells[0], "2");
        // Message counts.
        assert_eq!(rows[0].cells[2], "3");
        assert_eq!(rows[1].cells[2], "7");
    }

    #[test]
    fn the_engine_sourced_mcp_browser_is_read_only_and_states_what_it_does_not_know() {
        use coda_proto::mcp::{
            McpConfiguredState, McpListResult, McpRuntimeStatus, McpSecretRefDto, McpServerDto,
        };

        let result = McpListResult {
            enabled: true,
            manager_available: true,
            servers: vec![McpServerDto {
                name: "everything".into(),
                scope: "user".into(),
                transport: "stdio".into(),
                target_kind: "command".into(),
                target_display: "npx".into(),
                configured: McpConfiguredState::Enabled,
                runtime_status: McpRuntimeStatus::NotConnected,
                tool_count: None,
                env_var_names: vec!["TOKEN_NAME".into()],
                secret_refs: vec![McpSecretRefDto { name: "TOKEN_NAME".into(), resolved: None }],
                                last_error: None,
                                auth: None,
                            }],
                        };

                        let browser = mcp_from_engine(&result);
        // Not silently disabled: the surface exists, and says who owns it.
        assert!(browser.footer().contains("managed on the engine host"), "{:?}", browser.footer());
        // And offers no editing keys that would write the wrong machine's files.
        for key in ['n', 'e', 'd'] {
            assert!(
                !browser.footer().contains(&format!("{key} new"))
                    && !browser.footer().contains(&format!("{key} edit"))
                    && !browser.footer().contains(&format!("{key} delete")),
                "an editing key was offered for a session that cannot edit"
            );
        }

        let detail = browser.visible_items()[0].detail.clone();
        let joined = detail.join("\n");
        assert!(joined.contains("tools      unknown"), "an unknown tool count must not read as 0");
        assert!(
            joined.contains("secret     TOKEN_NAME (not checked)"),
            "an unverified reference must not claim to be unresolved: {joined}"
        );
        assert!(!joined.contains("coda-secret:"), "a secret target reached the UI");
    }

    #[test]
    fn a_disconnected_mcp_server_shows_its_last_error_and_how_to_restart_it() {
        use coda_proto::mcp::{McpConfiguredState, McpListResult, McpRuntimeStatus, McpServerDto};

        let dto = |name: &str, status, last_error: Option<&str>| McpServerDto {
            name: name.into(),
            scope: "user".into(),
            transport: "stdio".into(),
            target_kind: "command".into(),
            target_display: "npx".into(),
            configured: McpConfiguredState::Enabled,
            runtime_status: status,
            tool_count: None,
            env_var_names: Vec::new(),
            secret_refs: Vec::new(),
            last_error: last_error.map(str::to_string),
            auth: None,
        };
        let result = McpListResult {
            enabled: true,
            manager_available: true,
            servers: vec![
                dto("down", McpRuntimeStatus::NotConnected, Some("spawn failed")),
                dto("up", McpRuntimeStatus::Connected, None),
            ],
        };

        let browser = mcp_from_engine(&result);
        let items = browser.visible_items();
        let down = items.iter().find(|i| i.cells[1] == "down").unwrap().detail.join("\n");
        assert!(down.contains("runtime    disconnected (last error: spawn failed)"), "{down}");
        assert!(
            down.contains("restart    ask the agent to run restart_mcp_server for 'down'"),
            "{down}"
        );
        let up = items.iter().find(|i| i.cells[1] == "up").unwrap().detail.join("\n");
        assert!(!up.contains("restart "), "{up}");
    }

    #[test]
    fn mcp_auth_detail_shows_mode_account_expiry_and_errors() {
        use coda_proto::mcp::McpAuthStatusDto;

        let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let soon = now + chrono::Duration::minutes(45);
        let signed_in = McpAuthStatusDto {
            mode: "entra-broker".into(),
            account: Some("user@contoso.com".into()),
            expires_at_unix: Some(soon.timestamp()),
            last_error: None,
        };
        assert_eq!(
            mcp_auth_detail("docs", &signed_in, now, &Utc),
            vec![format!("auth       entra-broker · user@contoso.com · expires {}", soon.format("%H:%M"))]
        );

        let later = now + chrono::Duration::days(3);
        let far = McpAuthStatusDto { expires_at_unix: Some(later.timestamp()), ..signed_in.clone() };
        assert!(mcp_auth_detail("docs", &far, now, &Utc)[0]
            .ends_with(&format!("expires {}", later.format("%Y-%m-%d %H:%M"))));

        let past = now - chrono::Duration::minutes(5);
        let stale = McpAuthStatusDto { expires_at_unix: Some(past.timestamp()), ..signed_in.clone() };
        assert!(mcp_auth_detail("docs", &stale, now, &Utc)[0]
            .ends_with(&format!("expired {}", past.format("%H:%M"))));

        let failed = McpAuthStatusDto {
            mode: "entra-broker".into(),
            account: None,
            expires_at_unix: None,
            last_error: Some("AADSTS65001: consent required".into()),
        };
        assert_eq!(
            mcp_auth_detail("docs", &failed, now, &Utc),
            vec![
                "auth       entra-broker".to_string(),
                "auth error AADSTS65001: consent required".to_string(),
                "sign in    /mcp login docs".to_string(),
            ]
        );

        let bearer = McpAuthStatusDto { mode: "bearer".into(), account: None, expires_at_unix: None, last_error: None };
        assert_eq!(mcp_auth_detail("docs", &bearer, now, &Utc), vec!["auth       bearer".to_string()]);
    }

    #[test]
    fn the_engine_sourced_mcp_browser_shows_each_servers_auth() {
        use coda_proto::mcp::{
            McpAuthStatusDto, McpConfiguredState, McpListResult, McpRuntimeStatus, McpServerDto,
        };

        let result = McpListResult {
            enabled: true,
            manager_available: true,
            servers: vec![McpServerDto {
                name: "docs".into(),
                scope: "user".into(),
                transport: "http".into(),
                target_kind: "url".into(),
                target_display: "https://mcp.contoso.com/mcp".into(),
                configured: McpConfiguredState::Enabled,
                runtime_status: McpRuntimeStatus::NotConnected,
                tool_count: None,
                env_var_names: Vec::new(),
                secret_refs: Vec::new(),
                last_error: None,
                auth: Some(McpAuthStatusDto {
                    mode: "oauth".into(),
                    account: None,
                    expires_at_unix: None,
                    last_error: Some("sign-in timed out".into()),
                }),
            }],
        };
        let detail = mcp_from_engine(&result).visible_items()[0].detail.join("\n");
        assert!(detail.contains("auth       oauth"), "{detail}");
        assert!(detail.contains("auth error sign-in timed out"), "{detail}");
        assert!(detail.contains("sign in    /mcp login docs"), "{detail}");
    }

    #[test]
    fn format_session_age_just_now() {
        let t = Utc::now();
        assert_eq!(format_session_age(t), "just now");
    }

    #[test]
    fn format_session_age_minutes() {
        let t = Utc::now() - chrono::Duration::seconds(90);
        assert_eq!(format_session_age(t), "1m ago");
    }

    #[test]
    fn format_session_age_hours() {
        let t = Utc::now() - chrono::Duration::seconds(7200);
        assert_eq!(format_session_age(t), "2h ago");
    }

    #[test]
    fn format_session_age_days() {
        let t = Utc::now() - chrono::Duration::seconds(86400 * 3);
        assert_eq!(format_session_age(t), "3d ago");
    }


    #[test]
    fn every_browser_truncates_rows_to_its_column_widths() {
        let long = "x".repeat(200);
        let models_list = [model(&long, Some(&long), Some(200_000))];
        let browser = models(&models_list, None, "live");

        for (cell, column) in browser
            .format_row(browser.visible_items()[0])
            .iter()
            .zip(browser.columns())
        {
            assert!(
                coda_render::text::width(cell) <= column.max_width,
                "cell {cell:?} exceeds column {}",
                column.header
            );
        }
    }
}
