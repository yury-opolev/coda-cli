//! Entry point for the Coda terminal UI.

use anyhow::{Context, Result};
use clap::Parser;
use coda_diagnostics::ProcessRole;
use coda_render::theme::ColorDepth;
use coda_tui::cli::Cli;
use coda_tui::terminal::install_panic_hook;
use coda_tui::transcript::NoticeLevel;

/// Exit code of a launch cancelled with Ctrl+C before any session started
/// (128 + SIGINT, as shells report an interrupt).
const STARTUP_CANCELLED_EXIT: i32 = 130;

fn main() -> Result<()> {
    let cli = Cli::parse();
    coda_boot::check_home()?;
    let (ctx, forward_dir) = coda_tui::diagnostics::init(
        ProcessRole::Tui,
        cli.log_file.clone(),
        cli.diagnostic_verbosity.as_deref(),
        &cli.log_filter,
    )?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime")?;

    let result = runtime.block_on(coda_diagnostics::scope(ctx.clone(), run(cli, ctx.clone(), forward_dir)));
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

async fn run(cli: Cli, diagnostics: coda_diagnostics::DiagnosticContext, engine_log_dir: std::path::PathBuf) -> Result<()> {
    let paths = coda_tui::config::Paths::new(cli.resolved_directory()?);
    let startup_theme = coda_tui::appearance::startup_theme(&paths, ColorDepth::detect());
    // Startup warnings go into the transcript once the UI exists: printed to
    // the console now, they would vanish behind the alternate screen.
    let mut startup_notices = Vec::new();
    if let Some(warning) = startup_theme.warning {
        startup_notices.push((warning, NoticeLevel::Warning));
    }
    let theme = startup_theme.theme;

    // Before the engine, not after it. A launch whose selected provider has no
    // credential would otherwise exit on the engine's own startup error, with
    // the one screen that could fix it unreachable. An API-only launch returns
    // from here having opened no credential store at all.
    let command = coda_tui::startup::engine_command(&cli, |command| {
        coda_tui::diagnostics::forward_env(command, &diagnostics, &engine_log_dir)
    })?;
    let intent = coda_tui::preflight::LaunchIntent::from_launch(
        cli.access_mode(),
        None,
        &cli.engine_args,
        |key| std::env::var(key).ok(),
    );
    let command = match coda_tui::preflight::prepare_launch(
        command,
        &intent,
        &coda_tui::local::auth::AuthPort::profile(),
        &theme,
        !cli.no_mouse,
    )
    .await
    {
        coda_tui::preflight::Launch::Proceed { command, notes, .. } => {
            startup_notices.extend(notes.into_iter().map(|note| (note, NoticeLevel::Info)));
            command
        }
        // Cancelled, or impossible here: no engine is started and nothing was
        // changed.
        coda_tui::preflight::Launch::Abandoned(message) => {
            println!("{message}");
            return Ok(());
        }
    };

    // The terminal is entered now, before the engine starts, so a slow start
    // (an MCP server taking its time) shows an animated progress screen
    // instead of a silent console. A failure — or a Ctrl+C, which stops the
    // engine — restores the terminal first, so the error still prints as a
    // normal error rather than vanishing with a blank alternate screen; a run
    // without a terminal draws no screen at all. The launch — including the
    // local-maintenance contract it implies — is assembled by the library, so
    // this binary cannot disagree with the one `coda` runs.
    install_panic_hook();
    let access_mode = cli.access_mode();
    let app_theme = theme.clone();
    let started = coda_tui::startup::with_progress(!cli.no_mouse, &theme, |reporter| async move {
        coda_tui::startup::connect_reporting(command, app_theme, access_mode, &reporter).await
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
    let coda_tui::startup::Started { value: (mut app, engine, inbound), mut guard, typed_ahead } =
        started;
    for (notice, level) in startup_notices {
        app.push_notice(notice, level);
    }
    app.queue_input(typed_ahead);

    let started_at = std::time::Instant::now();
    let exit = app.run(&mut guard, inbound, engine, started_at).await;

    coda_tui::exit::finish_interactive(guard, exit)
}

#[cfg(test)]
coda_test_home::guard!();
