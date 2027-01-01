//! The unified `coda` binary.
//!
//! One executable, three modes, matching the C# CLI surface:
//!
//! ```text
//! coda                  interactive TUI
//! coda serve            JSON-RPC engine over stdio
//! coda run -p "<task>"  headless one-shot
//! ```
//!
//! The interactive mode drives the engine over the same JSON-RPC seam the C#
//! build used, but defaults the engine to **this same executable**. That keeps
//! one process model, one protocol, and one set of contract tests, while
//! removing the .NET dependency entirely. Running the agent in-process would
//! be marginally faster but would bypass the very boundary the contract tests
//! exercise, so it is deliberately not done here.

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use coda_boot::{parse_context_tier, parse_diagnostic_verbosity, parse_effort_level, resolve_system_prompt, SessionIntent, ServeArgs};
use coda_client::EngineCommand;
use coda_render::theme::ColorDepth;
use coda_tui::app::App;
use coda_tui::terminal::install_panic_hook;
use coda_tui::transcript::NoticeLevel;

/// Exit code of an interactive launch the user cancelled with Ctrl+C before
/// any session started (128 + SIGINT, as shells report an interrupt).
const STARTUP_CANCELLED_EXIT: i32 = 130;

#[derive(Debug, Parser)]
#[command(
    name = "coda",
    about = "Coda — an agentic coding assistant",
    // Reported from version.json rather than the crate version, so `--version`
    // agrees with the banner and continues the C# build's version line. Read
    // directly from `coda-boot` (the shared core-boundary crate `coda serve`'s
    // bootstrap uses) rather than through the TUI, per the same "core-owned
    // version, not routed through the TUI" rule `run_serve` follows below.
    version = coda_boot::version(),
    disable_help_subcommand = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    interactive: InteractiveArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the engine as a JSON-RPC server over stdio.
    Serve(ServeArgs),
    /// Send a single task, print the result, and exit.
    Run(RunArgs),
    /// Connect, disconnect, or report this machine's provider sign-in.
    ///
    /// Host-local maintenance of this profile's credential store, shared with
    /// `coda-engine auth` through `coda-boot`. It never starts, stops or
    /// reconnects an engine.
    Auth(coda_boot::auth_args::AuthArgs),
    /// List, install, enable, disable, update, approve or remove plugins.
    ///
    /// Host-local maintenance of this profile's plugin settings, approvals
    /// and git installs. Changes apply to the next engine instance.
    Plugin(coda_serve::plugins::cli::PluginArgs),
}

#[derive(Debug, Args)]
struct InteractiveArgs {
    /// Executable used to launch the engine. Defaults to this binary.
    #[arg(long, env = "CODA_ENGINE")]
    engine: Option<PathBuf>,

    /// Extra arguments passed to the engine after `serve`.
    #[arg(long = "engine-arg", value_name = "ARG", allow_hyphen_values = true)]
    engine_args: Vec<String>,

    /// Working directory for the session. Defaults to the current directory.
    #[arg(long, short = 'C', value_name = "DIR", visible_alias = "cwd")]
    directory: Option<PathBuf>,

    /// Write a debug log to this file.
    #[arg(long, value_name = "FILE")]
    log_file: Option<PathBuf>,

    /// Legacy compatibility hint: a `tracing` `EnvFilter` string (e.g. `debug`
    /// or `coda_client=trace`). Only its loudest named level (`trace` >
    /// `debug` > anything else) is used, as a fallback default for
    /// `--diagnostic-verbosity`. It does not enable arbitrary raw tracing.
    #[arg(long, env = "CODA_LOG", default_value = "warn")]
    log_filter: String,

    /// Diagnostic detail level for the essential operational log: normal,
    /// debug, or trace. Takes precedence over `--log-filter`/`CODA_LOG`.
    #[arg(long, value_name = "LEVEL", value_parser = parse_diagnostic_verbosity)]
    diagnostic_verbosity: Option<String>,

    /// Disable mouse capture, which some terminals handle poorly.
    #[arg(long)]
    no_mouse: bool,

    /// Continue the most recent session in this directory.
    #[arg(long = "continue", short = 'c', conflicts_with_all = ["resume", "fork"])]
    continue_latest: bool,

    /// Resume a session. Without an id, the most recent one.
    ///
    /// The exit summary prints this exact command, so it has to accept what it
    /// advertises.
    #[arg(long, short = 'r', value_name = "ID", num_args = 0..=1, conflicts_with = "fork")]
    resume: Option<Option<String>>,

    /// Open a copy of a session, leaving the original untouched.
    /// Without an id, copies the most recent one.
    #[arg(long, short = 'f', value_name = "ID", num_args = 0..=1)]
    fork: Option<Option<String>>,

    /// Name this session: 1 to 60 characters. A resumed session gets this name, and with --fork the
    /// new one does. push-messenger shows it when you connect the session.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// Initial reasoning-effort level: low, medium, high, xhigh, or max.
    ///
    /// Applied as a session-only override; does not persist to settings. The
    /// engine uses the saved per-model preference when this is not given.
    #[arg(long, value_name = "LEVEL", value_parser = parse_effort_level)]
    effort: Option<String>,

    /// Context tier for this session: default, long_context, or auto (the
    /// provider-reported window). Session-only; refused with a reason when the
    /// model does not offer the tier. See `/context tier`.
    #[arg(long = "context", value_name = "TIER", value_parser = parse_context_tier)]
    context_tier: Option<String>,

    /// Model to use for this session (session-only override, not saved).
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Provider to use (selects the model saved for that provider in settings).
    /// Has no effect when `--model` is also given.
    #[arg(long, value_name = "PROVIDER")]
    provider: Option<String>,

    /// Permission mode: default, acceptEdits, plan, or bypassPermissions.
    ///
    /// Session-only override. Aliases: ask=default, edits=acceptEdits, yolo=bypassPermissions.
    #[arg(long, value_name = "MODE", conflicts_with = "yolo")]
    permission_mode: Option<String>,

    /// Shorthand for `--permission-mode bypassPermissions`.
    /// Session-only override; does not persist to settings.
    #[arg(long, conflicts_with = "permission_mode")]
    yolo: bool,

    /// Reject with an error — `--yolo-safe` is not yet implemented.
    #[arg(long, hide = true)]
    yolo_safe: bool,

    /// Goal statement the model must fulfil before stopping.
    /// Session-only; the engine judges each turn against this goal.
    #[arg(long, value_name = "TEXT")]
    goal: Option<String>,

    /// Maximum wall-clock time allowed for the goal: `90s`, `30m`, `2h`, `7d`,
    /// or `none` for no limit. [default: 240h]
    #[arg(
        long,
        visible_alias = "goal-max-duration",
        value_name = "DURATION",
        requires = "goal"
    )]
    goal_timeout: Option<String>,

    /// Maximum number of continuation turns the goal supervisor may grant,
    /// or `none` for no limit. [default: 60000]
    #[arg(
        long,
        visible_alias = "goal-max-continuations",
        value_name = "N",
        requires = "goal",
        value_parser = coda_proto::parse_max_continuations
    )]
    max_continuations: Option<i32>,

    /// Custom system prompt for this session (session-only, not saved).
    /// Mutually exclusive with `--system-prompt-file`.
    #[arg(long, value_name = "TEXT", conflicts_with = "system_prompt_file")]
    system_prompt: Option<String>,

    /// Read the custom system prompt from this file (UTF-8).
    /// Mutually exclusive with `--system-prompt`.
    #[arg(long, value_name = "FILE", conflicts_with = "system_prompt")]
    system_prompt_file: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// The task to run.
    ///
    /// `allow_hyphen_values` matters here: a perfectly ordinary task such as
    /// `-p "--explain this flag"` would otherwise be rejected as an unknown
    /// argument.
    #[arg(
        long,
        short = 'p',
        value_name = "TEXT",
        required = true,
        allow_hyphen_values = true
    )]
    prompt: String,

    /// Emit machine-readable JSON instead of prose.
    #[arg(long)]
    json: bool,

    /// Working directory for the session.
    #[arg(long, value_name = "DIR", visible_alias = "directory")]
    cwd: Option<PathBuf>,

    /// Executable used to launch the engine. Defaults to this binary.
    #[arg(long, env = "CODA_ENGINE")]
    engine: Option<PathBuf>,

    /// Write a debug log to this file.
    #[arg(long, value_name = "FILE")]
    log_file: Option<PathBuf>,

    /// Legacy compatibility hint: a `tracing` `EnvFilter` string. Only its
    /// loudest named level is used, as a fallback default for
    /// `--diagnostic-verbosity`.
    #[arg(long, env = "CODA_LOG", default_value = "warn")]
    log_filter: String,

    /// Diagnostic detail level for the essential operational log: normal,
    /// debug, or trace. Takes precedence over `--log-filter`/`CODA_LOG`.
    #[arg(long, value_name = "LEVEL", value_parser = parse_diagnostic_verbosity)]
    diagnostic_verbosity: Option<String>,

    /// Initial reasoning-effort level: low, medium, high, xhigh, or max.
    #[arg(long, value_name = "LEVEL", value_parser = parse_effort_level)]
    effort: Option<String>,

    /// Context tier for this run: default, long_context, or auto.
    #[arg(long = "context", value_name = "TIER", value_parser = parse_context_tier)]
    context_tier: Option<String>,

    /// Model to use for this run (session-only override, not saved).
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Provider hint — used to select the model saved for that provider.
    #[arg(long, value_name = "PROVIDER")]
    provider: Option<String>,

    /// Permission mode: default, acceptEdits, plan, or bypassPermissions.
    #[arg(long, value_name = "MODE", conflicts_with = "yolo")]
    permission_mode: Option<String>,

    /// Shorthand for `--permission-mode bypassPermissions`.
    #[arg(long, conflicts_with = "permission_mode")]
    yolo: bool,

    /// Goal statement for the run.
    #[arg(long, value_name = "TEXT")]
    goal: Option<String>,

    /// Maximum wall-clock time for the goal: `90s`, `30m`, `2h`, `7d`, or
    /// `none` for no limit. [default: 240h]
    #[arg(
        long,
        visible_alias = "goal-max-duration",
        value_name = "DURATION",
        requires = "goal"
    )]
    goal_timeout: Option<String>,

    /// Maximum continuation turns the goal supervisor may grant, or `none`
    /// for no limit. [default: 60000]
    #[arg(
        long,
        visible_alias = "goal-max-continuations",
        value_name = "N",
        requires = "goal",
        value_parser = coda_proto::parse_max_continuations
    )]
    max_continuations: Option<i32>,

    /// Custom system prompt for this run (session-only, not saved).
    /// Mutually exclusive with `--system-prompt-file`.
    #[arg(long, value_name = "TEXT", conflicts_with = "system_prompt_file")]
    system_prompt: Option<String>,

    /// Read the custom system prompt from this file (UTF-8).
    /// Mutually exclusive with `--system-prompt`.
    #[arg(long, value_name = "FILE", conflicts_with = "system_prompt")]
    system_prompt_file: Option<PathBuf>,

    /// Continue the most recent session in this directory.
    #[arg(long = "continue", short = 'c', conflicts_with_all = ["resume", "fork"])]
    continue_latest: bool,

    /// Resume a session. Without an id, the most recent one.
    #[arg(long, short = 'r', value_name = "ID", num_args = 0..=1, conflicts_with = "fork")]
    resume: Option<Option<String>>,

    /// Open a copy of a session, leaving the original untouched.
    #[arg(long, short = 'f', value_name = "ID", num_args = 0..=1)]
    fork: Option<Option<String>>,
}

/// Resolves and opens this process's diagnostic logger for `coda`'s three
/// entrypoints (interactive/run/serve). Delegates directly to `coda-boot` —
/// the core-boundary crate `coda serve`'s bootstrap also uses — rather than
/// through the TUI: interactive and headless mode happen to be the same
/// `ProcessRole::Tui`/`ProcessRole::Run` frontend `coda-tui` also uses, but
/// the initializer itself has no TUI dependency, so there is no reason for
/// any of the three roles to reach through `coda_tui::diagnostics` (kept only
/// as a compatibility re-export) for something core-owned.
fn init_diagnostics(
    role: coda_diagnostics::ProcessRole,
    explicit_file: Option<PathBuf>,
    explicit_verbosity: Option<&str>,
    legacy_filter: &str,
) -> Result<(coda_diagnostics::DiagnosticContext, PathBuf)> {
    coda_boot::diagnostics::init(role, explicit_file, explicit_verbosity, legacy_filter)
}

/// Sets the environment variables a spawned engine child reads to correlate
/// its own diagnostic log with this process's run id and directory.
fn forward_diagnostics_env(command: EngineCommand, ctx: &coda_diagnostics::DiagnosticContext, directory: &std::path::Path) -> EngineCommand {
    coda_boot::diagnostics::forward_env(command, ctx, directory)
}

fn main() -> Result<()> {
    let mut cli = Cli::parse();
    coda_boot::check_home()?;

    // Host-local credential maintenance runs before diagnostics are opened and
    // exits without returning: an authorization URL or a device code belongs in
    // the ephemeral CLI surface only, never in a diagnostic log. It also needs
    // no engine, so it brings its own runtime rather than sharing this one.
    if matches!(cli.command, Some(Command::Auth(_))) {
        let Some(Command::Auth(auth)) = cli.command.take() else { unreachable!() };
        std::process::exit(coda_boot::auth_cli::run(auth));
    }

    if matches!(cli.command, Some(Command::Plugin(_))) {
        let Some(Command::Plugin(args)) = cli.command.take() else { unreachable!() };
        std::process::exit(coda_serve::plugins::cli::run(args));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime")?;

    match cli.command {
        Some(Command::Auth(_)) | Some(Command::Plugin(_)) => unreachable!("handled above"),
        Some(Command::Serve(args)) => {
            let (ctx, _forward_dir) = init_diagnostics(
                coda_diagnostics::ProcessRole::Serve,
                args.log_file.clone(),
                args.diagnostic_verbosity.as_deref(),
                &args.log_filter,
            )?;
            let result = runtime.block_on(coda_diagnostics::scope(ctx.clone(), run_serve(args)));
            ctx.record(coda_diagnostics::Event::EntrypointCompleted {
                exit_code: if result.is_ok() { 0 } else { 1 },
            });
            ctx.record(coda_diagnostics::Event::ProcessEnd {
                exit_code: if result.is_ok() { 0 } else { 1 },
            });
            result
        }
        Some(Command::Run(args)) => {
            let (ctx, forward_dir) = init_diagnostics(
                coda_diagnostics::ProcessRole::Run,
                args.log_file.clone(),
                args.diagnostic_verbosity.as_deref(),
                &args.log_filter,
            )?;
            let result = runtime.block_on(coda_diagnostics::scope(
                ctx.clone(),
                run_headless(args, ctx.clone(), forward_dir),
            ));
            match result {
                Ok(code) => {
                    // Recorded explicitly: `process::exit` skips `Drop`, so
                    // this is the only chance to note the process ending.
                    ctx.record(coda_diagnostics::Event::ProcessEnd { exit_code: code });
                    std::process::exit(code);
                }
                Err(err) => {
                    ctx.record(coda_diagnostics::Event::StartupFailure { category: "headless_setup" });
                    ctx.record(coda_diagnostics::Event::ProcessEnd { exit_code: 1 });
                    Err(err)
                }
            }
        }
        None => {
            let (ctx, forward_dir) = init_diagnostics(
                coda_diagnostics::ProcessRole::Tui,
                cli.interactive.log_file.clone(),
                cli.interactive.diagnostic_verbosity.as_deref(),
                &cli.interactive.log_filter,
            )?;
            let result = runtime.block_on(coda_diagnostics::scope(
                ctx.clone(),
                run_interactive(cli.interactive, ctx.clone(), forward_dir),
            ));
            if let Err(error) = &result {
                if error.downcast_ref::<coda_tui::startup::StartupCancelled>().is_some() {
                    // Cancelled with Ctrl+C: the conventional exit code for an
                    // interrupt, and the message without an `Error:` prefix.
                    eprintln!("{error:#}");
                    ctx.record(coda_diagnostics::Event::EntrypointCompleted { exit_code: STARTUP_CANCELLED_EXIT });
                    // Recorded explicitly: `process::exit` skips `Drop`.
                    ctx.record(coda_diagnostics::Event::ProcessEnd { exit_code: STARTUP_CANCELLED_EXIT });
                    std::process::exit(STARTUP_CANCELLED_EXIT);
                }
            }
            coda_tui::exit::end_runtime(runtime);
            ctx.record(coda_diagnostics::Event::EntrypointCompleted {
                exit_code: if result.is_ok() { 0 } else { 1 },
            });
            ctx.record(coda_diagnostics::Event::ProcessEnd {
                exit_code: if result.is_ok() { 0 } else { 1 },
            });
            result
        }
    }
}

/// Resolves the engine executable, defaulting to this binary so a standalone
/// `coda.exe` needs nothing else installed.
fn resolve_engine(explicit: Option<PathBuf>) -> Result<PathBuf> {
    match explicit {
        Some(path) => Ok(path),
        None => std::env::current_exe().context("failed to locate the running executable"),
    }
}

async fn run_serve(args: ServeArgs) -> Result<()> {
    // All flag-to-env-var translation and cwd handling is core-owned and
    // shared with `coda-engine`: `coda serve`'s bootstrap must not duplicate
    // it, only chain it with the transport this binary links.
    coda_boot::serve::prepare(&args)?;
    coda_serve::serve_stdio().await
}

async fn run_interactive(
    args: InteractiveArgs,
    diagnostics: coda_diagnostics::DiagnosticContext,
    engine_log_dir: PathBuf,
) -> Result<()> {
    // `--yolo-safe` is not yet implemented — reject explicitly rather than
    // accept-and-ignore, which would create a false sense of safety.
    if args.yolo_safe {
        anyhow::bail!(
            "--yolo-safe is not supported in this build; \
             use --permission-mode acceptEdits or --yolo instead"
        );
    }

    let working_dir = match &args.directory {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().context("failed to read the current directory")?,
    };

    // Resolve the system prompt before touching the terminal.
    let system_prompt = resolve_system_prompt(
        args.system_prompt.as_deref(),
        args.system_prompt_file.as_deref(),
    )?;

    let engine = resolve_engine(args.engine.clone())?;
    let mut command = EngineCommand::new(engine.as_os_str())
        .arg("serve")
        .working_dir(&working_dir);
    command = forward_diagnostics_env(command, &diagnostics, &engine_log_dir);
    for arg in &args.engine_args {
        command = command.arg(OsString::from(arg));
    }
    // Forward an explicit `--provider` to the engine so it selects that account
    // at startup and fails closed when it is unavailable — never silently
    // connecting a different provider (Finding C2). Passed as a child-only env
    // var so the parent process environment is untouched.
    if let Some(ref provider) = args.provider {
        command = command.env("CODA_SERVE_PROVIDER", provider.as_str());
    }

    let paths = coda_tui::config::Paths::new(&working_dir);
    let startup_theme = coda_tui::appearance::startup_theme(&paths, ColorDepth::detect());
    // Startup warnings go into the transcript once the UI exists: printed to
    // the console now, they would vanish behind the alternate screen.
    let mut startup_notices = Vec::new();
    if let Some(warning) = startup_theme.warning {
        startup_notices.push((warning, NoticeLevel::Warning));
    }
    let theme = startup_theme.theme;

    // Resolved by the engine, not by reading its files: the front-end spawns
    // the core, asks it read-only which sessions exist, and hands the answer
    // back through `initialize`. Done behind the startup progress screen,
    // which restores the terminal before any error leaves, so "no such
    // session" still prints as an ordinary error.
    let intent_for_session = SessionIntent::from_flags(
        args.continue_latest,
        args.resume.clone(),
        args.fork.clone(),
    );
    // The local maintenance gate is the client's own knowledge of how it
    // launched, never a flag the engine advertises: an engine cannot know
    // whether its client is this terminal or a browser elsewhere. A custom
    // `--engine`/`CODA_ENGINE` is treated as somebody else's machine.
    let access_mode = coda_tui::local::AccessMode::for_launch(
        args.engine.is_some() || std::env::var_os("CODA_ENGINE").is_some(),
    );

    // Before the engine, and before the terminal. A first run — or a launch
    // whose explicitly-named provider has no credential — is offered the
    // sign-in here, because once the engine has failed closed there is no
    // session in which `/setup` could be typed. An API-only launch returns
    // from this having opened no credential store and read no settings.
    let intent = coda_tui::preflight::LaunchIntent::from_launch(
        access_mode,
        args.provider.as_deref(),
        &args.engine_args,
        |key| std::env::var(key).ok(),
    );
    let launch = coda_tui::preflight::prepare_launch(
        command,
        &intent,
        &coda_tui::local::auth::AuthPort::profile(),
        &theme,
        !args.no_mouse,
    )
    .await;
    // An explicit `--model` names a model *for an account*. The wizard cannot
    // change which account an explicit `--provider` asked for, but it can
    // connect something other than a saved default that had no credential —
    // and then the model this launch carries belongs to the account that is no
    // longer connected.
    let startup_model = args.model.clone().filter(|_| launch.keeps_model_intent());
    let command = match launch {
        coda_tui::preflight::Launch::Proceed { command, notes, .. } => {
            startup_notices.extend(notes.into_iter().map(|note| (note, NoticeLevel::Info)));
            command
        }
        // Cancelled, or impossible without a terminal: no engine is started,
        // and nothing on this machine was changed.
        coda_tui::preflight::Launch::Abandoned(message) => {
            println!("{message}");
            return Ok(());
        }
    };

    // The terminal is entered now, before the engine starts, so a slow start
    // (an MCP server taking its time) shows an animated progress screen —
    // phase, detail and elapsed time — instead of a silent console. Every
    // failure below, and a Ctrl+C (which stops the engine), restores the
    // terminal *before* the error is returned, so it still prints as a normal
    // error rather than vanishing with a blank alternate screen. Without a
    // terminal (redirected output) no screen is drawn at all.
    install_panic_hook();
    let args = &args;
    let system_prompt = &system_prompt;
    let startup_model = &startup_model;
    let intent_for_session = &intent_for_session;
    let working_dir = &working_dir;
    let app_theme = theme.clone();
    let started = coda_tui::startup::with_progress(!args.no_mouse, &theme, |reporter| async move {
        let observer = reporter.clone();
        let (mut app, engine_process, inbound) = App::boot_observed(
            command,
            app_theme,
            intent_for_session,
            access_mode,
            &mut move |status| observer.status(status),
            reporter.stopped(),
        )
        .await?;

        reporter.set(coda_tui::startup::PHASE_APPLYING);
        // Each pre-launch RPC aborts the launch on failure, and so does a
        // cancel; either way the engine is shut down before the error leaves.
        let applied = tokio::select! {
            applied = apply_startup_options(&mut app, args, startup_model, system_prompt) => Some(applied),
            _ = reporter.stopped() => None,
        };
        match applied {
            // A Ctrl+C that landed just as the options were applied still
            // cancels: the startup drops whatever this returns, which would
            // kill the engine rather than stop it.
            Some(Ok(())) if !reporter.is_stopped() => {}
            Some(Err(err)) => {
                let _ = engine_process.shutdown(std::time::Duration::from_secs(5)).await;
                return Err(err);
            }
            // The user is waiting on Ctrl+C: no grace period.
            Some(Ok(())) | None => {
                let _ = engine_process.shutdown(std::time::Duration::ZERO).await;
                return Err(coda_tui::startup::StartupCancelled.into());
            }
        }

        // The banner is seeded into the transcript rather than printed to the
        // raw console: printed before the alternate screen it would be wiped
        // the instant that screen is entered, so the user would never see it.
        // The exit summary still prints, because by then the screen has been
        // released.
        app.push_banner(&working_dir.to_string_lossy());
        Ok((app, engine_process, inbound))
    })
    .await;
    let started = match started {
        Ok(started) => started,
        Err(error) => {
            // The terminal is restored by now; what the transcript would have
            // shown still matters when the launch failed (not when the user
            // cancelled it).
            if error.downcast_ref::<coda_tui::startup::StartupCancelled>().is_none() {
                for (notice, _) in &startup_notices {
                    eprintln!("{notice}");
                }
            }
            return Err(error);
        }
    };
    let coda_tui::startup::Started { value: (mut app, engine_process, inbound), mut guard, typed_ahead } =
        started;
    for (notice, level) in startup_notices {
        app.push_notice(notice, level);
    }
    app.queue_input(typed_ahead);

    let started_at = std::time::Instant::now();
    let exit = app.run(&mut guard, inbound, engine_process, started_at).await;

    // Cleanup has finished and no input reader survives the loop. The summary
    // is written after the alternate screen is released, so it survives in
    // the scrollback: it reports what the session cost and how to get back to
    // it — even when cleanup failed, in which case the error still follows on
    // stderr and the process exits nonzero.
    coda_tui::exit::finish_interactive(guard, exit)
}

/// The launch flags that are applied over the running session before the UI
/// opens. The first failure is returned; the caller shuts the engine down.
async fn apply_startup_options(
    app: &mut App,
    args: &InteractiveArgs,
    startup_model: &Option<String>,
    system_prompt: &Option<String>,
) -> Result<()> {
    // Order matters (Finding C1): the model/provider (the active identity) is
    // established FIRST, and reasoning-effort is applied LAST. Effort is
    // recorded per-model, so applying it before a model switch would leave the
    // explicit level attached to the previous model and silently dropped.
    if let Some(ref model) = startup_model {
        app.apply_cli_model(model).await?;
    }
    // `--provider` on its own deliberately sets no model. The engine was told
    // which provider to connect (`CODA_SERVE_PROVIDER`, forwarded above) and
    // resolves the model for the credential it actually connected, from its
    // own host's settings. A front-end that resolved one here would overrule
    // that with a value read from *this* machine — which, for an engine this
    // process did not start, is somebody else's file.
    // Verify the engine actually connected the requested provider. A custom
    // engine that ignored the request, or a native engine that fell back, is
    // caught here and fails the launch rather than talking to the wrong account.
    if let Some(ref provider) = args.provider {
        app.verify_cli_provider(provider).await?;
    }
    let perm_mode = if args.yolo {
        Some("bypassPermissions".to_owned())
    } else {
        args.permission_mode.clone()
    };
    if let Some(ref mode) = perm_mode {
        app.apply_cli_permission_mode(mode).await?;
    }
    if args.goal.is_some() || args.goal_timeout.is_some() || args.max_continuations.is_some() {
        app.apply_cli_goal(
            args.goal.as_deref(),
            args.goal_timeout.as_deref(),
            args.max_continuations,
        )
        .await?;
    }
    if let Some(ref name) = args.name {
        app.apply_cli_name(name).await;
    }
    if let Some(ref prompt) = system_prompt {
        app.apply_cli_system_prompt(prompt).await?;
    }
    // The context tier is per model too, so it follows the model.
    if let Some(ref tier) = args.context_tier {
        app.apply_cli_context(tier).await?;
    }
    // Effort last, after the active model is settled (Finding C1).
    if let Some(ref level) = args.effort {
        app.apply_cli_effort(level).await?;
    }
    Ok(())
}

/// Runs a single task without a terminal UI and returns the process exit code.
///
/// Streams assistant text to stdout as it arrives so a long task shows
/// progress rather than appearing hung. With `--json` a single object is
/// emitted at the end instead, so the output stays machine-parseable.
async fn run_headless(
    args: RunArgs,
    diagnostics: coda_diagnostics::DiagnosticContext,
    engine_log_dir: PathBuf,
) -> Result<i32> {
    use coda_client::Inbound;
    use coda_proto::messages::{method, PromptParams};

    let working_dir = match &args.cwd {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().context("failed to read the current directory")?,
    };

    // Resolve system prompt before spawning the engine.
    let system_prompt = resolve_system_prompt(
        args.system_prompt.as_deref(),
        args.system_prompt_file.as_deref(),
    )?;

    // Resolve the session intent (resume/continue/fork) — through the engine,
    // exactly as the interactive front-end does. Headless mode shares the
    // bootstrap helper so the two cannot drift apart on what `--continue` in
    // an empty directory means, and so neither of them reads a transcript.
    let intent = SessionIntent::from_flags(
        args.continue_latest,
        args.resume.clone(),
        args.fork.clone(),
    );

    let engine = resolve_engine(args.engine.clone())?;
    let mut command = EngineCommand::new(engine.as_os_str())
        .arg("serve")
        .working_dir(&working_dir);
    command = forward_diagnostics_env(command, &diagnostics, &engine_log_dir);
    // Headless runs end with the turn and the engine exits with it, so the
    // main agent parks until the tasks it started (commands, subagents) have
    // finished and reported, then lets the model finish.
    command = command.env("CODA_RUN_WAIT_FOR_TASKS", "1");
    // Forward an explicit `--provider` so the engine selects that account at
    // startup and fails closed if unavailable (Finding C2).
    if let Some(ref provider) = args.provider {
        command = command.env("CODA_SERVE_PROVIDER", provider.as_str());
    }

    let booted = coda_tui::api::boot::boot(command, &intent, "coda-run")
        .await
        .map_err(anyhow::Error::new)?;
    let coda_tui::api::boot::Booted {
        engine: engine_process,
        mut inbound,
        connection,
        initialize: initialized,
        session_id: booted_session_id,
        notices: boot_notices,
        ..
    } = booted;
    for notice in &boot_notices {
        eprintln!("{notice}");
    }
    let diagnostics = diagnostics.with_session(booted_session_id.clone());
    coda_tui::diagnostics::record_engine_log_path(
        &diagnostics, initialized.telemetry_log_path.as_deref(),
    );

    // Helper: apply an RPC that must succeed before the prompt is sent.
    // A rejection or transport error shuts down the engine and returns an error.
    macro_rules! must_apply {
        ($method:expr, $params:expr, $flag:expr) => {{
            let response = connection
                .request($method, Some($params))
                .await
                .with_context(|| format!("failed to apply {}", $flag))?;
            let ok = response.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
            if !ok {
                let note = response
                    .get("note")
                    .or_else(|| response.get("error"))
                    .and_then(|n| n.as_str())
                    .unwrap_or("rejected");
                let _ = engine_process.shutdown(std::time::Duration::from_secs(5)).await;
                anyhow::bail!("{} was not applied: {note}", $flag);
            }
        }};
    }

    // Apply startup overrides with the active identity (model/provider) FIRST
    // and reasoning-effort LAST (Finding C1): effort is recorded per-model, so
    // applying it before a model switch would attach it to the wrong model and
    // silently drop it.
    if let Some(ref model) = args.model {
        must_apply!(
            method::SET_MODEL,
            serde_json::json!({ "model": model }),
            format!("--model {model}")
        );
    }
    // As in interactive mode: `--provider` selects an account, and the model
    // for it is the engine's own resolution, made against the credential it
    // connected. Pushing one from here would override engine-owned state with
    // this machine's settings.
    // Verify the engine connected the requested provider; fail closed on a
    // mismatch rather than running against a different account (Finding C2).
    if let Some(ref provider) = args.provider {
        let cap = connection
            .request(method::REASONING_CAPABILITY, None)
            .await
            .with_context(|| format!("failed to verify --provider {provider}"))?;
        let active = cap.get("providerId").and_then(|v| v.as_str()).unwrap_or("");
        let want = coda_serve::host::canonical_provider(provider);
        if !coda_serve::host::canonical_provider(active).eq_ignore_ascii_case(&want) {
            let _ = engine_process.shutdown(std::time::Duration::from_secs(5)).await;
            anyhow::bail!(
                "requested provider '{provider}' but the engine connected '{active}'; \
                 refusing to run against a different account"
            );
        }
    }
    let perm_mode = if args.yolo {
        Some("bypassPermissions".to_owned())
    } else {
        args.permission_mode.clone()
    };
    if let Some(ref mode) = perm_mode {
        must_apply!(
            method::SET_PERMISSION_MODE,
            serde_json::json!({ "mode": mode }),
            format!("--permission-mode {mode}")
        );
    }
    if args.goal.is_some() || args.goal_timeout.is_some() || args.max_continuations.is_some() {
        must_apply!(
            method::SET_GOAL,
            serde_json::json!({
                "goal": args.goal,
                "maxDuration": args.goal_timeout,
                "maxContinuations": args.max_continuations,
            }),
            "--goal"
        );
    }
    if let Some(ref prompt_text) = system_prompt {
        must_apply!(
            method::SET_SYSTEM_PROMPT,
            serde_json::json!({ "text": prompt_text }),
            "--system-prompt"
        );
    }
    // The context tier is per model too, so it follows the model.
    if let Some(ref tier) = args.context_tier {
        must_apply!(
            method::SET_CONTEXT_TIER,
            serde_json::json!({ "tier": tier }),
            format!("--context {tier}")
        );
    }
    // Effort last, after the active model is settled (Finding C1).
    if let Some(ref level) = args.effort {
        must_apply!(
            method::SET_EFFORT,
            serde_json::json!({ "effort": level }),
            format!("--effort {level}")
        );
    }

    let params = serde_json::to_value(PromptParams::text(&args.prompt))
        .context("failed to serialise the prompt")?;
    let mut pending = connection.send_request(method::PROMPT, Some(params))?;

    // Drain notifications until the turn ends, collecting assistant text.
    let mut reply = String::new();
    let mut failure: Option<String> = None;
    let mut response = None;
    loop {
        tokio::select! {
        biased;
        incoming = inbound.recv() => match incoming {
            Some(Inbound::Notification { method, params }) => {
                let event = coda_proto::events::Event::parse(&method, params.as_ref());
                match event {
                    coda_proto::events::Event::AssistantText { delta } => {
                        if !args.json {
                            print!("{delta}");
                            use std::io::Write;
                            let _ = std::io::stdout().flush();
                        }
                        reply.push_str(&delta);
                    }
                    coda_proto::events::Event::Error { message } => {
                        failure = Some(message);
                    }
                    coda_proto::events::Event::Notice { message, .. } => eprintln!("{message}"),
                    e if e.ends_turn() => break,
                    _ => {}
                }
            }
            // A server-initiated request cannot be answered without a user, so
            // let the responder drop: the engine's fail-closed default applies
            // and a permission prompt denies rather than silently allowing.
            Some(Inbound::Request { .. }) => {}
            None => break,
        },
        received = &mut pending => {
            // A preflight RPC rejection emits no turn-complete notification.
            response = Some(received);
            break;
        }
        }
    }

    let received = match response {
        Some(response) => response,
        None => pending.await,
    };
    let result = match received {
        Ok(Ok(value)) => Some(value),
        Ok(Err(error)) => {
            failure.get_or_insert(error.message);
            None
        }
        Err(_) => {
            failure.get_or_insert("engine disconnected before returning the turn result".into());
            None
        }
    };
    // `shutdown` closes the child's stdin by dropping the engine's *own*
    // internal connection/sender; this clone must go first, or the writer
    // task (and the child's stdin) stays alive and the engine sits blocked
    // reading for the whole grace period before being force-killed.
    drop(connection);
    let _ = engine_process.shutdown(std::time::Duration::from_secs(5)).await;

    let ok = result
        .as_ref()
        .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
        .unwrap_or(false);
    let error = failure.or_else(|| {
        result
            .as_ref()
            .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_owned)))
    });

    if args.json {
        let payload = serde_json::json!({
            "ok": ok && error.is_none(),
            "reply": reply,
            "error": error,
        });
        println!("{}", serde_json::to_string(&payload).unwrap_or_default());
    } else {
        if !reply.is_empty() {
            println!();
        }
        if let Some(message) = &error {
            eprintln!("error: {message}");
        }
    }

    Ok(if ok && error.is_none() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_arguments_selects_interactive_mode() {
        let cli = Cli::try_parse_from(["coda"]).expect("parse");
        assert!(cli.command.is_none());
    }

    #[test]
    fn plugin_is_a_subcommand() {
        let cli = Cli::try_parse_from(["coda", "plugin", "install", "x@m", "--yes"]).expect("parse");
        assert!(matches!(cli.command, Some(Command::Plugin(_))));
        let cli = Cli::try_parse_from(["coda", "plugin", "marketplace", "add", "m", "--path", "."]).expect("parse");
        assert!(matches!(cli.command, Some(Command::Plugin(_))));
        assert!(Cli::try_parse_from(["coda", "plugin", "marketplace", "add", "m"]).is_err(), "--path or --git required");
    }

    #[test]
    fn serve_is_a_subcommand() {
        let cli = Cli::try_parse_from(["coda", "serve"]).expect("parse");
        assert!(matches!(cli.command, Some(Command::Serve(_))));
    }

    #[test]
    fn run_requires_a_prompt() {
        assert!(Cli::try_parse_from(["coda", "run"]).is_err());
        let cli = Cli::try_parse_from(["coda", "run", "-p", "do a thing"]).expect("parse");
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.prompt, "do a thing"),
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// A task beginning with `-` must not be mistaken for a flag.
    #[test]
    fn a_prompt_may_begin_with_a_dash() {
        let cli = Cli::try_parse_from(["coda", "run", "-p", "--explain this"]).expect("parse");
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.prompt, "--explain this"),
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// A syntactically invalid `--effort` is rejected by the parser, before any
    /// engine is spawned or terminal entered (Finding 5).
    #[test]
    fn run_rejects_an_invalid_effort_level() {
        assert!(
            Cli::try_parse_from(["coda", "run", "-p", "x", "--effort", "ludicrous"]).is_err(),
            "an unknown effort level must fail at parse time"
        );
    }

    #[test]
    fn run_accepts_and_lowercases_a_valid_effort_level() {
        let cli =
            Cli::try_parse_from(["coda", "run", "-p", "x", "--effort", "XHIGH"]).expect("parse");
        match cli.command {
            Some(Command::Run(args)) => assert_eq!(args.effort.as_deref(), Some("xhigh")),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn serve_accepts_an_effort_level() {
        let cli = Cli::try_parse_from(["coda", "serve", "--effort", "high"]).expect("parse");
        match cli.command {
            Some(Command::Serve(args)) => assert_eq!(args.effort.as_deref(), Some("high")),
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn context_tier_flags_parse_and_normalise_on_both_launch_surfaces() {
        match Cli::try_parse_from(["coda", "run", "-p", "x", "--context", "Long-Context"]).expect("parse").command {
            Some(Command::Run(args)) => assert_eq!(args.context_tier.as_deref(), Some("long_context")),
            other => panic!("expected run, got {other:?}"),
        }
        let cli = Cli::try_parse_from(["coda", "--context", "default"]).expect("parse");
        assert_eq!(cli.interactive.context_tier.as_deref(), Some("default"));
        assert!(Cli::try_parse_from(["coda", "--context", "huge"]).is_err());
        assert!(Cli::try_parse_from(["coda", "run", "-p", "x", "--context", "1m"]).is_err());
    }

    #[test]
    fn interactive_rejects_an_invalid_effort_level() {
        assert!(
            Cli::try_parse_from(["coda", "--effort", "ludicrous"]).is_err(),
            "an unknown effort level must fail at parse time for interactive mode too"
        );
    }

    // `parse_effort_level`'s accepted set is tested directly in `coda-boot`,
    // its new home; this crate only re-tests it wired through `Cli` above.

    /// Without `--engine`, the engine is this executable, so a standalone
    /// binary needs nothing else on the system.
    #[test]
    fn the_engine_defaults_to_the_running_executable() {
        let resolved = resolve_engine(None).expect("resolve");
        assert_eq!(resolved, std::env::current_exe().expect("current exe"));
    }

    #[test]
    fn an_explicit_engine_overrides_the_default() {
        let resolved = resolve_engine(Some(PathBuf::from("other.exe"))).expect("resolve");
        assert_eq!(resolved, PathBuf::from("other.exe"));
    }

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    fn interactive(args: &[&str]) -> InteractiveArgs {
        let mut argv = vec!["coda"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).expect("parse").interactive
    }

    #[test]
    fn resume_accepts_the_form_the_exit_summary_prints() {
        // The exit summary ends with `coda --resume <id>`. Rejecting that was
        // the app advertising a command it did not have.
        let args = interactive(&["--resume", "90260319-1f67-4c7c-9b41-2f6ff38d96f1"]);
        assert_eq!(
            SessionIntent::from_flags(args.continue_latest, args.resume, args.fork),
            SessionIntent::Resume("90260319-1f67-4c7c-9b41-2f6ff38d96f1".into())
        );
    }

    #[test]
    fn a_flag_after_the_id_is_not_swallowed_as_the_id() {
        // `--resume <id> --yolo` is what a user actually types. If the id were
        // greedy the trailing flag would vanish into it.
        let args = interactive(&["--resume", "abc123", "--no-mouse"]);
        assert!(args.no_mouse, "the trailing flag was swallowed");
        assert_eq!(
            SessionIntent::from_flags(args.continue_latest, args.resume, args.fork),
            SessionIntent::Resume("abc123".into())
        );
    }

    #[test]
    fn a_name_goes_with_each_way_to_open_a_session() {
        for flags in [&[][..], &["--resume"], &["--resume", "abc123"], &["--continue"], &["--fork"]] {
            let plain = interactive(flags);
            let named = interactive(&[flags, &["--name", "Release notes"]].concat());
            assert_eq!(named.name.as_deref(), Some("Release notes"));
            assert_eq!(
                SessionIntent::from_flags(named.continue_latest, named.resume, named.fork),
                SessionIntent::from_flags(plain.continue_latest, plain.resume, plain.fork),
            );
        }
        // Refused in the session, with one line.
        assert_eq!(interactive(&["--name", ""]).name.as_deref(), Some(""));
    }

    #[test]
    fn the_short_forms_match_the_long_ones() {
        for (short, long) in [("-c", "--continue"), ("-r", "--resume"), ("-f", "--fork")] {
            let a = interactive(&[short]);
            let b = interactive(&[long]);
            assert_eq!(
                SessionIntent::from_flags(a.continue_latest, a.resume, a.fork),
                SessionIntent::from_flags(b.continue_latest, b.resume, b.fork),
                "{short} and {long} disagree"
            );
        }
    }

    #[test]
    fn bare_resume_and_continue_both_mean_the_most_recent() {
        let resume = interactive(&["--resume"]);
        assert_eq!(
            SessionIntent::from_flags(resume.continue_latest, resume.resume, resume.fork),
            SessionIntent::Latest
        );
    }

    #[test]
    fn the_session_flags_refuse_to_be_combined() {
        // Two intents is a mistake with no sensible reading, and picking one
        // silently is how a resume ends up starting an empty session.
        for pair in [
            ["--continue", "--resume"],
            ["--continue", "--fork"],
            ["--resume", "--fork"],
        ] {
            let mut argv = vec!["coda"];
            argv.extend_from_slice(&pair);
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "{pair:?} were accepted together"
            );
        }
    }

    #[test]
    fn no_session_flag_starts_fresh() {
        let args = interactive(&[]);
        assert_eq!(
            SessionIntent::from_flags(args.continue_latest, args.resume, args.fork),
            SessionIntent::New
        );
    }

    // ─── New parity flag tests ──────────────────────────────────────────────

    fn run(args: &[&str]) -> RunArgs {
        let mut argv = vec!["coda", "run", "-p", "x"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv).expect("parse").command {
            Some(Command::Run(a)) => a,
            other => panic!("expected run, got {other:?}"),
        }
    }

    fn serve(args: &[&str]) -> ServeArgs {
        let mut argv = vec!["coda", "serve"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv).expect("parse").command {
            Some(Command::Serve(a)) => a,
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn run_accepts_model_flag() {
        let a = run(&["--model", "claude-opus-5"]);
        assert_eq!(a.model.as_deref(), Some("claude-opus-5"));
    }

    #[test]
    fn run_accepts_provider_flag() {
        let a = run(&["--provider", "anthropic"]);
        assert_eq!(a.provider.as_deref(), Some("anthropic"));
    }

    #[test]
    fn run_accepts_permission_mode_flag() {
        let a = run(&["--permission-mode", "acceptEdits"]);
        assert_eq!(a.permission_mode.as_deref(), Some("acceptEdits"));
    }

    #[test]
    fn run_yolo_sets_bypass_shorthand() {
        let a = run(&["--yolo"]);
        assert!(a.yolo);
        assert!(!a.permission_mode.is_some());
    }

    #[test]
    fn run_yolo_and_permission_mode_are_mutually_exclusive() {
        assert!(
            Cli::try_parse_from(["coda", "run", "-p", "x", "--yolo", "--permission-mode", "plan"])
                .is_err(),
            "--yolo and --permission-mode must conflict"
        );
    }

    #[test]
    fn run_accepts_goal_flag() {
        let a = run(&["--goal", "complete the task"]);
        assert_eq!(a.goal.as_deref(), Some("complete the task"));
    }

    #[test]
    fn run_goal_timeout_requires_goal() {
        assert!(
            Cli::try_parse_from(["coda", "run", "-p", "x", "--goal-timeout", "30m"]).is_err(),
            "--goal-timeout without --goal must fail"
        );
    }

    /// An operator must be able to say "no ceiling" in the same word on both
    /// dimensions; `none` on the continuation flag becomes the wire sentinel.
    #[test]
    fn run_accepts_none_as_an_unlimited_goal_budget() {
        for token in coda_proto::UNLIMITED_TOKENS {
            let a = run(&[
                "--goal",
                "ship it",
                "--goal-timeout",
                token,
                "--max-continuations",
                token,
            ]);
            assert_eq!(a.goal_timeout.as_deref(), Some(token));
            assert_eq!(
                a.max_continuations,
                Some(coda_proto::UNLIMITED_CONTINUATIONS),
                "{token} must parse to the unlimited sentinel"
            );
        }
    }

    /// The sentinel must not be typeable directly: a stray `-1` is far more
    /// likely to be a mistake than a deliberate request for no limit.
    #[test]
    fn run_rejects_a_negative_continuation_count() {
        for bad in ["-1", "-5", "lots"] {
            assert!(
                Cli::try_parse_from([
                    "coda",
                    "run",
                    "-p",
                    "x",
                    "--goal",
                    "ship it",
                    "--max-continuations",
                    bad,
                ])
                .is_err(),
                "--max-continuations {bad} must be rejected"
            );
        }
    }

    #[test]
    fn run_accepts_goal_with_timeout_and_continuations() {
        let a = run(&["--goal", "ship it", "--goal-timeout", "2h", "--max-continuations", "5"]);
        assert_eq!(a.goal.as_deref(), Some("ship it"));
        assert_eq!(a.goal_timeout.as_deref(), Some("2h"));
        assert_eq!(a.max_continuations, Some(5));
    }

    #[test]
    fn run_goal_max_duration_alias_works() {
        let a = run(&["--goal", "x", "--goal-max-duration", "30m"]);
        assert_eq!(a.goal_timeout.as_deref(), Some("30m"));
    }

    #[test]
    fn run_goal_max_continuations_alias_works() {
        let a = run(&["--goal", "x", "--goal-max-continuations", "3"]);
        assert_eq!(a.max_continuations, Some(3));
    }

    #[test]
    fn run_accepts_system_prompt_flag() {
        let a = run(&["--system-prompt", "Be terse."]);
        assert_eq!(a.system_prompt.as_deref(), Some("Be terse."));
    }

    #[test]
    fn run_system_prompt_and_file_are_mutually_exclusive() {
        assert!(
            Cli::try_parse_from([
                "coda", "run", "-p", "x",
                "--system-prompt", "text",
                "--system-prompt-file", "file.txt"
            ])
            .is_err(),
            "--system-prompt and --system-prompt-file must conflict"
        );
    }

    #[test]
    fn run_accepts_resume_continue_fork() {
        let a = run(&["--resume", "abc123"]);
        assert_eq!(
            SessionIntent::from_flags(a.continue_latest, a.resume, a.fork),
            SessionIntent::Resume("abc123".into())
        );
        let a = run(&["--continue"]);
        assert_eq!(
            SessionIntent::from_flags(a.continue_latest, a.resume, a.fork),
            SessionIntent::Latest
        );
        let a = run(&["--fork"]);
        assert_eq!(
            SessionIntent::from_flags(a.continue_latest, a.resume, a.fork),
            SessionIntent::Fork(None)
        );
    }

    #[test]
    fn serve_accepts_model_flag() {
        let a = serve(&["--model", "gpt-5"]);
        assert_eq!(a.model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn serve_yolo_flag_is_accepted() {
        let a = serve(&["--yolo"]);
        assert!(a.yolo);
    }

    #[test]
    fn serve_api_key_and_endpoint_accepted() {
        let a = serve(&["--api-key", "sk-test", "--endpoint", "https://proxy.example.com"]);
        assert_eq!(a.api_key.as_deref(), Some("sk-test"));
        assert_eq!(a.endpoint.as_deref(), Some("https://proxy.example.com"));
    }

    #[test]
    fn serve_endpoint_requires_api_key() {
        assert!(
            Cli::try_parse_from(["coda", "serve", "--endpoint", "https://x.com"]).is_err(),
            "--endpoint without --api-key must fail"
        );
    }

    #[test]
    fn interactive_accepts_model_and_system_prompt() {
        let a = interactive(&["--model", "gpt-5", "--system-prompt", "Be helpful."]);
        assert_eq!(a.model.as_deref(), Some("gpt-5"));
        assert_eq!(a.system_prompt.as_deref(), Some("Be helpful."));
    }

    // `resolve_system_prompt` itself is tested directly in `coda-boot`, its
    // new home; this crate's `interactive_accepts_model_and_system_prompt`
    // above already covers it wired through `Cli`.
}}

#[cfg(test)]
coda_test_home::guard!();
