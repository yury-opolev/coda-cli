//! Finishing a turn without monopolising the UI owner.

use coda_client::Inbound;
use tokio::sync::mpsc;

use super::{App, TurnOutcome};

/// The most queued engine frames applied in one event-loop step while a turn
/// finishes. Between chunks the loop reads input and draws.
pub(super) const DRAIN_BUDGET: usize = 256;

/// A turn whose outcome has arrived but whose queued frames are still being
/// applied.
pub(super) struct PendingFinish {
    outcome: TurnOutcome,
    /// Frames still owed to the reply: those queued when the outcome arrived,
    /// less the ones already applied.
    remaining: usize,
}

impl App {
    /// Ends the turn, but only after the engine frames already queued have
    /// been applied.
    ///
    /// The transport queues all of a turn's notifications *before* it
    /// resolves `session/prompt`, so the turn's trailing frames are all
    /// already in `inbound` when the outcome arrives. The event loop's select
    /// is unbiased and applies one inbound frame per iteration, so on a fast
    /// stream it can pick the outcome while the reply's last deltas are still
    /// queued; finishing first closes the reply and those deltas open a
    /// second assistant block, splitting one reply mid-word.
    ///
    /// Drained here rather than by biasing the select: a biased select would
    /// starve keyboard input for as long as a backlog lasts. The drain takes
    /// exactly the frames queued on entry, so a steady stream of unrelated
    /// notifications cannot stall the UI, and takes them at most
    /// [`DRAIN_BUDGET`] per call: a longer backlog is parked in
    /// `pending_finish` and the event loop calls [`Self::continue_finish`]
    /// once per iteration, reading input and drawing in between. While it is
    /// parked the loop's own `recv` is paused, so a frame that arrived after
    /// the outcome is still applied after the turn ends, exactly as if the
    /// whole backlog had been drained at once.
    ///
    /// Stops early on a disconnection (the loop's `recv` reports it) or a
    /// staged restart (frames from the engine being replaced are never
    /// applied); the turn is finished either way.
    pub(super) fn finish_turn(&mut self, inbound: &mut mpsc::UnboundedReceiver<Inbound>, outcome: TurnOutcome) {
        self.pending_finish = Some(PendingFinish { outcome, remaining: inbound.len() });
        self.continue_finish(inbound);
    }

    /// Applies the next chunk of a finishing turn, and finishes it once
    /// nothing it owes is left. Does nothing when no turn is finishing.
    pub(super) fn continue_finish(&mut self, inbound: &mut mpsc::UnboundedReceiver<Inbound>) {
        let Some(mut pending) = self.pending_finish.take() else { return };
        let mut budget = DRAIN_BUDGET;
        loop {
            if !self.engine_connected || self.restarted.is_some() {
                pending.remaining = 0;
            }
            if pending.remaining == 0 || budget == 0 {
                break;
            }
            let Ok(message) = inbound.try_recv() else {
                pending.remaining = 0;
                break;
            };
            self.on_inbound(message);
            pending.remaining -= 1;
            budget -= 1;
        }
        if pending.remaining == 0 {
            self.on_turn_finished(pending.outcome);
        } else {
            self.pending_finish = Some(pending);
        }
    }
}
