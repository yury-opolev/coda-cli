//! Shutdown keeps the renderer alive until cleanup relinquishes its resources.

use std::future::Future;
use std::io;

use anyhow::{anyhow, Result};
use crossterm::event::Event;
use futures::{Stream, StreamExt};

use crate::exit::InteractiveExit;
use crate::lifecycle::{self, Control, Driven, Progress};
use crate::terminal::TerminalGuard;
use coda_render::theme::Theme;

pub(super) fn combine<T>(outcome: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (outcome, cleanup) {
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(error)) => Err(error),
        (Err(original), Err(cleanup)) => {
            let message = format!("{original}; cleanup failed: {cleanup:#}");
            Err(original.context(message))
        }
    }
}

pub(super) async fn feedback(
    cleanup: impl Future<Output = InteractiveExit>,
    guard: &mut TerminalGuard,
    theme: &Theme,
) -> InteractiveExit {
    let events = futures::stream::unfold((), |_| async {
        Some((crate::terminal::read_event().await, ()))
    })
    .boxed();
    let mut progress = Progress::new("Shutting down", "");
    drive_shutdown(cleanup, events, |frame, acknowledged| {
        progress.frame = frame;
        progress.acknowledged = acknowledged;
        let hint = if acknowledged {
            "Shutdown is already in progress; waiting for safe cleanup."
        } else {
            "Finishing session and stopping engine."
        };
        guard
            .terminal()
            .draw(|f| lifecycle::render(f, f.area(), &progress, hint, theme))
            .map(|_| ())
    })
    .await
}

/// Shutdown cannot be cancelled: Ctrl+C is only acknowledged, and cleanup
/// always runs to completion.
fn classify(event: &Event) -> Control {
    match event {
        Event::Key(key) if lifecycle::is_cancel_key(key, false) => Control::Acknowledge,
        Event::Resize(..) => Control::Redraw,
        _ => Control::Ignore,
    }
}

async fn drive_shutdown(
    cleanup: impl Future<Output = InteractiveExit>,
    events: impl Stream<Item = io::Result<Event>> + Unpin,
    draw: impl FnMut(usize, bool) -> io::Result<()>,
) -> InteractiveExit {
    let started = std::time::Instant::now();
    coda_diagnostics::record(coda_diagnostics::Event::ShutdownStart);
    match lifecycle::drive("shutdown", cleanup, events, classify, draw).await {
        Driven::Finished {
            output: mut exit,
            feedback_error,
        } => {
            coda_diagnostics::record(coda_diagnostics::Event::ShutdownPhase {
                phase: "cleanup",
                duration_ms: started.elapsed().as_millis() as u64,
                outcome: if exit.outcome.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
            });
            exit.outcome = combine(exit.outcome, feedback_error.map_or(Ok(()), Err));
            exit
        }
        // Unreachable: `classify` never cancels, because shutdown cannot be
        // cancelled. Were it reached, the cleanup — and the summary it builds
        // — would already have been dropped, so only the error is left.
        Driven::Cancelled { feedback_error } => InteractiveExit {
            summary: None,
            outcome: combine(
                Err(anyhow!("shutdown was cancelled before cleanup finished")),
                feedback_error.map_or(Ok(()), Err),
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branding::ExitSummary;
    use anyhow::Context;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Duration;

    #[tokio::test]
    async fn cleanup_keeps_animating_and_only_acknowledges_further_input() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        let mut frames = Vec::new();
        let input = futures::stream::iter([
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
            ))),
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))),
        ]);
        let cleanup = async {
            InteractiveExit {
                summary: Some(ExitSummary::default()),
                outcome: rx.await.context("cleanup was abandoned"),
            }
        };
        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            drive_shutdown(cleanup, input, |frame, ack| {
                frames.push((frame, ack));
                if frame == 3 {
                    tx.take().unwrap().send(()).unwrap();
                }
                Ok(())
            }),
        )
        .await
        .expect("shutdown must finish");
        exit.outcome.expect("cleanup");
        assert!(exit.summary.is_some());
        assert_eq!(frames[0], (0, false), "feedback precedes cleanup polling");
        assert!(
            frames.contains(&(0, true)),
            "Ctrl+C is acknowledged at once: {frames:?}"
        );
        assert_eq!(frames.last(), Some(&(3, true)));
    }

    #[tokio::test]
    async fn a_render_failure_does_not_abandon_cleanup_or_hide_its_original_error() {
        let completed = std::cell::Cell::new(false);
        let exit = drive_shutdown(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                completed.set(true);
                InteractiveExit {
                    summary: Some(ExitSummary {
                        session_id: Some("s1".into()),
                        ..Default::default()
                    }),
                    outcome: Err(anyhow::anyhow!("original application failure")),
                }
            },
            futures::stream::pending(),
            |_, _| Err(io::Error::other("draw failed")),
        )
        .await;
        assert!(completed.get());
        let message = exit.outcome.unwrap_err().to_string();
        assert!(message.contains("original application failure"));
        assert!(message.contains("shutdown rendering failed"), "{message}");
        assert!(message.contains("draw failed"));
        assert_eq!(
            exit.summary.and_then(|s| s.session_id).as_deref(),
            Some("s1")
        );
    }

    #[tokio::test]
    async fn an_input_failure_does_not_abandon_cleanup_and_keeps_the_summary() {
        let completed = std::cell::Cell::new(false);
        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            drive_shutdown(
                async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    completed.set(true);
                    InteractiveExit {
                        summary: Some(ExitSummary {
                            session_id: Some("s1".into()),
                            ..Default::default()
                        }),
                        outcome: Ok(()),
                    }
                },
                futures::stream::iter([Err(io::Error::other("console read failed"))]),
                |_, _| Ok(()),
            ),
        )
        .await
        .expect("shutdown must finish");
        assert!(completed.get());
        assert_eq!(
            exit.summary.and_then(|s| s.session_id).as_deref(),
            Some("s1")
        );
        let message = format!("{:#}", exit.outcome.unwrap_err());
        assert!(message.contains("shutdown input failed"), "{message}");
        assert!(message.contains("console read failed"), "{message}");
    }

    #[tokio::test]
    async fn a_render_failure_after_clean_cleanup_is_reported_but_keeps_the_summary() {
        let exit = drive_shutdown(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                InteractiveExit {
                    summary: Some(ExitSummary::default()),
                    outcome: Ok(()),
                }
            },
            futures::stream::pending(),
            |_, _| Err(io::Error::other("draw failed")),
        )
        .await;
        assert!(exit.summary.is_some());
        assert!(format!("{:#}", exit.outcome.unwrap_err()).contains("draw failed"));
    }
}
