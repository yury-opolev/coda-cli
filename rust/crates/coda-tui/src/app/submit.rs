//! Submitting the composer's draft: to the engine as a prompt or a steer, or
//! locally as a slash command or a `!` command.

use coda_proto::messages::{self, method};

use super::{image, queue, shell, App};
use crate::commands;
use crate::state::UiEvent;
use crate::transcript::NoticeLevel;

impl App {
    /// Takes the draft out of the composer and submits it — or, while
    /// engine-bound actions must wait (a reconciliation read in flight, a
    /// finished turn's backlog still being applied, earlier actions still
    /// held), holds it to be submitted, exactly the same way, afterwards.
    pub(super) async fn submit(&mut self) {
        let text = self.composer.take_submission();
        if text.trim().is_empty() {
            self.staged_images.clear();
            return;
        }
        let pastes = std::mem::take(&mut self.pastes_since_submit);
        // Never queued behind a restart: the engine it would reach is about to
        // change or be confirmed, and a silently held prompt is a surprise. A
        // `!` command never touches the engine, so it runs regardless.
        if shell::parse(&text).is_none() && self.restart_blocked("your message or command") {
            self.composer.set_text(text);
            self.pastes_since_submit = pastes;
            return;
        }
        // A `!` command never touches the engine and no longer blocks this
        // task, so it runs now even while engine-bound actions are held.
        // Slash commands are all held: most of them talk to the engine.
        if self.must_hold() && shell::parse(&text).is_none() {
            self.defer_submission(text, pastes);
            return;
        }
        if self.names_removed_image(&text) {
            self.composer.set_text(text);
            self.pastes_since_submit = pastes;
            self.notice(
                "Your message refers to an image that is no longer attached, so it was not sent; \
                 it is still in the input.",
                NoticeLevel::Warning,
            );
            return;
        }
        self.submit_text(text, pastes).await;
    }

    /// Whether `text` would go to the engine as a message naming, by marker,
    /// an image no longer staged — one that would silently not go with it.
    pub(super) fn names_removed_image(&self, text: &str) -> bool {
        commands::parse(text).is_none()
            && shell::parse(text).is_none()
            && image::references_unstaged(&self.staged_images, text)
    }

    /// Submits a draft already taken from the composer, carrying `pastes`
    /// pastes.
    pub(super) async fn submit_text(&mut self, text: String, pastes: u32) {
        let record_paste = |submission: &'static str| {
            if pastes > 0 {
                coda_diagnostics::record(coda_diagnostics::Event::PasteDraftSubmitted {
                    pastes,
                    submission,
                });
            }
        };

        if let Some(invocation) = commands::parse(&text) {
            record_paste("command");
            // Commands are dispatched without consuming staged images; the images
            // remain for the next real user turn.
            self.run_command(invocation).await;
            return;
        }

        // `!cmd` is the user's own shell escape: it runs on its own task,
        // without a model round-trip, and reports back through the event
        // loop. Checked after slash commands only because the two prefixes
        // cannot collide; neither order would change behaviour.
        if let Some(command) = shell::parse(&text) {
            record_paste("shell");
            self.start_shell(text.clone(), command);
            return;
        }

        // A message typed mid-turn is steered into the running turn rather
        // than dropped or forced to wait for it to finish.
        let images = image::images_for_draft(&self.staged_images, &text);
        if !self.engine_connected {
            // The draft is put back, never sent and never queued for an
            // automatic resend: reconnecting is a decision, and so is sending.
            self.composer.set_text(text);
            self.notice(
                "Not connected to an engine, so nothing was sent. Your message is still here. \
                 Run /provider or /login to connect.",
                NoticeLevel::Warning,
            );
            return;
        }
        if self.state.is_busy() {
            // An engine that predates image steering would ignore `images`
            // and queue the text alone, so the whole draft stays here instead.
            if !images.is_empty() && !self.view.steering_images_capable() {
                self.composer.set_text(text);
                self.notice(queue::IMAGES_NEED_NEWER_ENGINE, NoticeLevel::Warning);
                return;
            }
            record_paste("steer");
            self.steer(text, images).await;
            return;
        }

        // Use the text as the displayed turn label; blank text with images
        // still needs something in the transcript.
        let display = if text.is_empty() {
            "[image]".to_string()
        } else {
            text.clone()
        };
        let params = match serde_json::to_value(messages::PromptParams {
            text: Some(text.clone()),
            images,
            sender: None,
        }) {
            Ok(params) => params,
            Err(error) => {
                self.composer.set_text(text);
                self.notice(format!("Could not prepare prompt: {error}"), NoticeLevel::Error);
                return;
            }
        };
        match self.connection.send_request(method::PROMPT, Some(params)) {
            Ok(receiver) => {
                record_paste("prompt");
                image::release_sent(&mut self.staged_images, &text);
                self.apply(UiEvent::Submitted { text: display });
                self.turn = Some(receiver);
            }
            Err(error) => {
                self.composer.set_text(text);
                self.notice(format!("Could not send prompt; draft retained: {error}"), NoticeLevel::Error);
            }
        }
    }

    /// Submits a programmatic prompt to the engine on behalf of a command.
    ///
    /// Used by `/init` and `/skill` to inject model-directed work into the
    /// running session without touching the composer.
    pub(super) async fn submit_programmatic(&mut self, text: String) {
        if !self.engine_connected {
            self.notice(
                "Not connected to an engine; nothing was sent. Run /provider to connect.",
                NoticeLevel::Warning,
            );
            return;
        }
        if self.state.is_busy() {
            self.notice("A turn is already running; try again when ready.", NoticeLevel::Warning);
            return;
        }
        self.apply(UiEvent::Submitted { text: text.clone() });
        let params = serde_json::to_value(messages::PromptParams::text(text)).unwrap_or_default();
        match self.connection.send_request(method::PROMPT, Some(params)) {
            Ok(receiver) => self.turn = Some(receiver),
            Err(error) => self.apply(UiEvent::TurnFinished {
                interrupted: false,
                error: Some(error.to_string()),
            }),
        }
    }
}
