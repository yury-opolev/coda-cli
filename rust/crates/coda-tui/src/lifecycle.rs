//! Progress feedback for long lifecycle work: startup, engine restarts and
//! shutdown. The work keeps running while a spinner, phase and elapsed time
//! stay on screen, so the user never stares at a frozen terminal.

use std::future::Future;
use std::io;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::{Stream, StreamExt};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::render::glyphs::SPINNER;
use coda_render::theme::{Role, Theme};

/// How often the progress surface is redrawn while work runs.
pub const FRAME: Duration = Duration::from_millis(80);

/// What the work is doing right now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub phase: String,
    pub detail: Option<String>,
}

impl Status {
    pub fn new(phase: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            detail: None,
        }
    }

    pub fn with_detail(self, detail: impl Into<String>) -> Self {
        Self {
            detail: Some(detail.into()),
            ..self
        }
    }
}

/// Everything a progress surface shows.
#[derive(Debug, Clone)]
pub struct Progress {
    pub title: String,
    pub status: Status,
    pub started: Instant,
    pub frame: usize,
    /// A cancel or acknowledge key was seen.
    pub acknowledged: bool,
}

impl Progress {
    pub fn new(title: impl Into<String>, phase: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            status: Status::new(phase),
            started: Instant::now(),
            frame: 0,
            acknowledged: false,
        }
    }

    pub fn set(&mut self, status: Status) {
        self.status = status;
    }

    pub fn advance(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    pub fn spinner(&self) -> &'static str {
        SPINNER[self.frame % SPINNER.len()]
    }

    /// "<title>: <phase>…", "<title>…" when the phase is empty, or the phase
    /// alone ("Starting engine…") when there is no title.
    pub fn headline(&self) -> String {
        if self.title.is_empty() {
            let mut chars = self.status.phase.chars();
            let phase: String = match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            };
            format!("{phase}…")
        } else if self.status.phase.is_empty() {
            format!("{}…", self.title)
        } else {
            format!("{}: {}…", self.title, self.status.phase)
        }
    }

    pub fn elapsed_label(&self, now: Instant) -> String {
        format_elapsed(now.saturating_duration_since(self.started))
    }
}

/// "3.4s" under ten seconds, "12s" under a minute, "1m 05s" beyond.
pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 10 {
        format!("{secs}.{}s", elapsed.subsec_millis() / 100)
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

/// Ctrl+C (press or repeat) always cancels; Esc only when `esc_cancels`.
pub fn is_cancel_key(key: &KeyEvent, esc_cancels: bool) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    match key.code {
        KeyCode::Char('c') => key.modifiers.contains(KeyModifiers::CONTROL),
        KeyCode::Esc => esc_cancels,
        _ => false,
    }
}

/// Draws the progress box centred over `area`: spinner and headline, detail,
/// elapsed time and a dimmed hint. Areas too small for a border get the
/// bare lines instead.
pub fn render(frame: &mut Frame, area: Rect, progress: &Progress, hint: &str, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let first = format!("{} {}", progress.spinner(), progress.headline());
    let detail = progress.status.detail.clone().unwrap_or_default();
    let elapsed = format!("elapsed {}", progress.elapsed_label(Instant::now()));
    let longest = [first.as_str(), detail.as_str(), elapsed.as_str(), hint]
        .iter()
        .map(|line| line.width())
        .max()
        .unwrap_or(0);
    let lines = vec![
        Line::from(Span::styled(first, theme.style(Role::PromptAccent))),
        Line::from(detail),
        Line::from(elapsed),
        Line::from(Span::styled(
            hint.to_string(),
            theme.style(Role::Notification),
        )),
    ];

    if area.width < 20 || area.height < 6 {
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines).style(theme.surface()), area);
        return;
    }

    let width = area
        .width
        .min(48.max(longest.saturating_add(6)).min(u16::MAX as usize) as u16);
    let height = area.height.min(8);
    let region = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, region);
    let block = Block::default()
        .title(" Coda ")
        .borders(Borders::ALL)
        .border_style(theme.style(Role::PromptAccent))
        .padding(Padding::new(2, 2, 1, 1))
        .style(theme.surface());
    let inner = block.inner(region);
    frame.render_widget(block, region);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// What an input event means to a running progress surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Stop: the work is dropped.
    Cancel,
    /// Note the key (the hint changes) but keep working.
    Acknowledge,
    /// Draw at once, e.g. after a resize.
    Redraw,
    Ignore,
}

/// How [`drive`] ended. `feedback_error` is the first render or input
/// failure; it never stopped the work.
pub enum Driven<T> {
    Finished {
        output: T,
        feedback_error: Option<anyhow::Error>,
    },
    Cancelled {
        feedback_error: Option<anyhow::Error>,
    },
}

/// Runs `work` while keeping a progress surface alive: the first frame is
/// drawn before `work` is polled, then one frame per [`FRAME`]. Input is
/// classified by `classify`; a [`Control::Cancel`] drops `work` and returns.
/// `label` ("startup", "shutdown") names the failures it records.
pub async fn drive<T, I>(
    label: &'static str,
    work: impl Future<Output = T>,
    mut inputs: impl Stream<Item = io::Result<I>> + Unpin,
    mut classify: impl FnMut(&I) -> Control,
    mut draw: impl FnMut(usize, bool) -> io::Result<()>,
) -> Driven<T> {
    let mut feedback_error: Option<anyhow::Error> = None;
    let mut redraw = |frame: usize, acknowledged: bool, error: &mut Option<anyhow::Error>| {
        if let Err(failure) = draw(frame, acknowledged) {
            error.get_or_insert_with(|| {
                anyhow::Error::new(failure).context(format!("{label} rendering failed"))
            });
        }
    };
    redraw(0, false, &mut feedback_error);
    let mut tick = tokio::time::interval(FRAME);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    let mut frame = 0usize;
    let mut acknowledged = false;
    let mut input_open = true;
    tokio::pin!(work);
    loop {
        tokio::select! {
            output = &mut work => return Driven::Finished { output, feedback_error },
            item = inputs.next(), if input_open => match item {
                Some(Ok(item)) => match classify(&item) {
                    Control::Cancel => {
                        redraw(frame, true, &mut feedback_error);
                        return Driven::Cancelled { feedback_error };
                    }
                    Control::Acknowledge => {
                        acknowledged = true;
                        redraw(frame, acknowledged, &mut feedback_error);
                    }
                    Control::Redraw => redraw(frame, acknowledged, &mut feedback_error),
                    Control::Ignore => {}
                },
                Some(Err(failure)) => {
                    input_open = false;
                    feedback_error.get_or_insert_with(|| {
                        anyhow::Error::new(failure).context(format!("{label} input failed"))
                    });
                }
                None => input_open = false,
            },
            _ = tick.tick() => {
                frame = frame.wrapping_add(1);
                redraw(frame, acknowledged, &mut feedback_error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn no_input() -> futures::stream::Pending<io::Result<()>> {
        futures::stream::pending()
    }

    #[tokio::test]
    async fn feedback_is_drawn_before_the_work_is_polled_and_keeps_animating() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        let polled = std::cell::Cell::new(false);
        let mut draws = Vec::new();
        let driven = tokio::time::timeout(
            Duration::from_secs(2),
            drive(
                "startup",
                async {
                    polled.set(true);
                    rx.await.unwrap();
                    42
                },
                no_input(),
                |_| Control::Ignore,
                |frame, ack| {
                    draws.push((frame, ack, polled.get()));
                    if frame == 3 {
                        tx.take().unwrap().send(()).unwrap();
                    }
                    Ok(())
                },
            ),
        )
        .await
        .expect("work must finish");
        match driven {
            Driven::Finished {
                output,
                feedback_error,
            } => {
                assert_eq!(output, 42);
                assert!(feedback_error.is_none());
            }
            Driven::Cancelled { .. } => panic!("not cancelled"),
        }
        assert_eq!(draws[0], (0, false, false), "feedback precedes polling");
        assert!(draws.len() >= 4, "{draws:?}");
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn cancel_drops_the_work_within_one_frame() {
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(dropped.clone());
        let mut draws = Vec::new();
        let driven = tokio::time::timeout(
            Duration::from_millis(200),
            drive(
                "startup",
                async move {
                    let _guard = guard;
                    futures::future::pending::<()>().await
                },
                futures::stream::iter([Ok(())]),
                |_| Control::Cancel,
                |frame, ack| {
                    draws.push((frame, ack));
                    Ok(())
                },
            ),
        )
        .await
        .expect("cancel must be prompt");
        assert!(matches!(
            driven,
            Driven::Cancelled {
                feedback_error: None
            }
        ));
        assert!(dropped.load(Ordering::SeqCst), "work is dropped");
        assert_eq!(draws.last().map(|d| d.1), Some(true));
    }

    #[tokio::test]
    async fn acknowledge_redraws_at_once_and_does_not_stop_the_work() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        let mut draws = Vec::new();
        let driven = tokio::time::timeout(
            Duration::from_secs(2),
            drive(
                "shutdown",
                async { rx.await.unwrap() },
                futures::stream::iter([Ok(())]),
                |_| Control::Acknowledge,
                |frame, ack| {
                    draws.push((frame, ack));
                    if frame == 2 {
                        tx.take().unwrap().send("done").unwrap();
                    }
                    Ok(())
                },
            ),
        )
        .await
        .expect("work must finish");
        assert!(matches!(
            driven,
            Driven::Finished {
                output: "done",
                feedback_error: None
            }
        ));
        assert_eq!(
            draws[1],
            (0, true),
            "acknowledged without waiting for a tick"
        );
        assert_eq!(draws.last(), Some(&(2, true)));
    }

    #[tokio::test]
    async fn a_resize_redraws_without_waiting_for_the_ticker() {
        let mut draws = Vec::new();
        let driven = drive(
            "startup",
            tokio::time::sleep(Duration::from_millis(200)),
            futures::stream::iter([Ok(())]),
            |_| Control::Redraw,
            |frame, ack| {
                draws.push((frame, ack));
                Ok(())
            },
        )
        .await;
        assert!(matches!(
            driven,
            Driven::Finished {
                feedback_error: None,
                ..
            }
        ));
        assert_eq!(&draws[..2], &[(0, false), (0, false)], "{draws:?}");
        assert!(draws.contains(&(1, false)));
    }

    #[tokio::test]
    async fn a_render_failure_is_reported_and_the_work_still_finishes() {
        let driven = drive(
            "startup",
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                7
            },
            no_input(),
            |_| Control::Ignore,
            |_, _| Err(io::Error::other("draw failed")),
        )
        .await;
        let Driven::Finished {
            output,
            feedback_error,
        } = driven
        else {
            panic!("not cancelled");
        };
        assert_eq!(output, 7);
        let message = format!("{:#}", feedback_error.expect("reported"));
        assert!(message.contains("startup rendering failed"), "{message}");
        assert!(message.contains("draw failed"), "{message}");
    }

    #[tokio::test]
    async fn an_input_failure_closes_input_and_the_work_still_finishes() {
        let reads = std::cell::Cell::new(0);
        let inputs = futures::stream::repeat_with(|| {
            reads.set(reads.get() + 1);
            Err::<(), _>(io::Error::other("console read failed"))
        });
        let driven = tokio::time::timeout(
            Duration::from_secs(2),
            drive(
                "startup",
                async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    7
                },
                inputs,
                |_| unreachable!("no item was read"),
                |_, _| Ok(()),
            ),
        )
        .await
        .expect("work must finish");
        let Driven::Finished {
            output,
            feedback_error,
        } = driven
        else {
            panic!("not cancelled");
        };
        assert_eq!(output, 7);
        assert_eq!(reads.get(), 1, "input is closed after a failure");
        let message = format!("{:#}", feedback_error.expect("reported"));
        assert!(message.contains("startup input failed"), "{message}");
        assert!(message.contains("console read failed"), "{message}");
    }

    #[test]
    fn elapsed_is_formatted_for_humans() {
        assert_eq!(format_elapsed(Duration::from_millis(400)), "0.4s");
        assert_eq!(format_elapsed(Duration::from_millis(9_990)), "9.9s");
        assert_eq!(format_elapsed(Duration::from_millis(12_700)), "12s");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "1m 05s");
        let progress = Progress::new("Starting Coda", "");
        let later = progress.started + Duration::from_millis(3_400);
        assert_eq!(progress.elapsed_label(later), "3.4s");
    }

    #[test]
    fn headline_omits_an_empty_phase() {
        let mut progress = Progress::new("Shutting down", "");
        assert_eq!(progress.headline(), "Shutting down\u{2026}");
        progress.set(Status::new("Restarting engine"));
        assert_eq!(
            progress.headline(),
            "Shutting down: Restarting engine\u{2026}"
        );
    }

    #[test]
    fn headline_without_a_title_is_the_capitalised_phase() {
        let mut progress = Progress::new("", "starting engine");
        assert_eq!(progress.headline(), "Starting engine\u{2026}");
        progress.set(Status::new("\u{e9}tat"));
        assert_eq!(progress.headline(), "\u{c9}tat\u{2026}");
        progress.set(Status::new(""));
        assert_eq!(progress.headline(), "\u{2026}");
    }

    #[test]
    fn esc_cancels_only_when_allowed() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(is_cancel_key(&ctrl_c, false));
        assert!(is_cancel_key(&esc, true));
        assert!(!is_cancel_key(&esc, false));
        assert!(!is_cancel_key(
            &KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            true
        ));
        let mut release = ctrl_c;
        release.kind = KeyEventKind::Release;
        assert!(!is_cancel_key(&release, true));
    }

    fn screen(width: u16, height: u16, progress: &Progress) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        let theme = Theme::default();
        terminal
            .draw(|f| render(f, f.area(), progress, "Ctrl+C: cancel", &theme))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn render_shows_the_title_phase_detail_and_elapsed() {
        let mut progress = Progress::new("Reloading plugins", "Restarting engine");
        progress.set(Status::new("Restarting engine").with_detail("3 plugins loaded"));
        let text = screen(70, 12, &progress);
        assert!(
            text.contains("Reloading plugins: Restarting engine\u{2026}"),
            "{text}"
        );
        assert!(text.contains("3 plugins loaded"), "{text}");
        assert!(text.contains("elapsed"), "{text}");
        assert!(text.contains("Ctrl+C: cancel"), "{text}");
        screen(10, 3, &progress);
        screen(1, 1, &progress);
    }
}
