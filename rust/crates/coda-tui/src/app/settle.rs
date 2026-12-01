//! The engine reconciliation reads, kept in flight rather than awaited.
//!
//! The fence owes the engine three reads from time to time — the state
//! snapshot, the conversation and the notification mailbox — and each one
//! used to be awaited at the end of a loop iteration. A peer that took its
//! time held the whole loop for as long as the read's bound: no keystroke was
//! read and no frame was drawn for up to twenty seconds per read.
//!
//! Each read is now split into two synchronous halves around its future. The
//! issue half does everything the read did before its `await` and returns a
//! [`SettleOp`]; the loop keeps that op in `App::settle_op` and polls its
//! future in its own `select!`, next to the terminal. The completion half does
//! everything the read did after its `await`, on the UI owner, when the reply
//! (or the bound) arrives. The future itself owns a clone of the connection
//! and touches no application state: there is still exactly one reducer.
//!
//! At most one read is in flight, and a new one is only issued once the last
//! has completed, so equivalent refreshes are never stacked and outstanding
//! work is bounded by one request. While one is in flight the loop consumes
//! no engine-ordered input, so everything that arrives around a read is
//! applied in exactly the order it was when the read was awaited in place.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use coda_proto::history::GetHistoryResult;
use coda_proto::responses::PendingMessagesResult;
use coda_proto::state::StateSnapshot;

use super::serve::ReadFailure;
use super::App;
use crate::api;

/// The answer to one reconciliation read, already bounded and classified.
pub(in crate::app) enum SettleReply {
    State(Result<StateSnapshot, ReadFailure>),
    History(Result<GetHistoryResult, ReadFailure>),
    PendingMessages(Result<PendingMessagesResult, ReadFailure>),
}

/// What a completion needs to know about the read it completes, fixed when
/// the read was issued.
pub(in crate::app) enum SettleContext {
    /// The raw-request watermark taken immediately before the read went out.
    State { received_before: u64 },
    /// The window the conversation was asked for.
    History { window: api::HistoryWindow },
    PendingMessages,
}

/// One reconciliation read in flight.
pub(in crate::app) struct SettleOp {
    /// The instant the read was issued at; its retry schedule is measured
    /// from here, exactly as when the read was awaited in place.
    pub(in crate::app) now: Instant,
    pub(in crate::app) context: SettleContext,
    pub(in crate::app) future: Pin<Box<dyn Future<Output = SettleReply> + Send>>,
}

impl SettleOp {
    /// Wraps a read, and polls it once so its request is on the wire before
    /// anything else the loop does — the order the engine sees is the order
    /// it saw when the read was awaited in place.
    pub(in crate::app) fn new(
        now: Instant,
        context: SettleContext,
        read: impl Future<Output = SettleReply> + Send + 'static,
    ) -> Self {
        let mut future: Pin<Box<dyn Future<Output = SettleReply> + Send>> = Box::pin(read);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        if let Poll::Ready(reply) = future.as_mut().poll(&mut cx) {
            future = Box::pin(std::future::ready(reply));
        }
        Self { now, context, future }
    }
}

impl App {
    /// Awaits an issued read in place and completes it.
    #[cfg(test)]
    pub(in crate::app) async fn run_settle(&mut self, op: SettleOp) {
        let SettleOp { now, context, future } = op;
        let reply = future.await;
        self.complete_settle(now, context, reply);
    }

    /// Applies a read's reply through the completion half of the read that
    /// issued it.
    fn complete_settle(&mut self, now: Instant, context: SettleContext, reply: SettleReply) {
        match (context, reply) {
            (SettleContext::State { received_before }, SettleReply::State(read)) => {
                self.complete_resync(received_before, now, read)
            }
            (SettleContext::History { window }, SettleReply::History(read)) => {
                self.complete_rehydrate(window, now, read)
            }
            (SettleContext::PendingMessages, SettleReply::PendingMessages(read)) => {
                self.complete_pending_messages(now, read)
            }
            _ => unreachable!("a reply always belongs to the read that issued it"),
        }
    }

    /// The loop's settle branch fired: the read in flight has its answer.
    pub(in crate::app) fn on_settle_reply(&mut self, reply: SettleReply) {
        let Some(op) = self.settle_op.take() else { return };
        self.complete_settle(op.now, op.context, reply);
    }

    /// Whether the loop may consume engine-ordered input — inbound frames,
    /// the turn's outcome, task replies — right now.
    ///
    /// Not while a read is in flight: when reads were awaited in place
    /// nothing arrived between a read's request and its completion, and the
    /// fence's handling of what arrives around a read depends on that.
    pub(in crate::app) fn accepts_engine_input(&self) -> bool {
        self.settle_op.is_none()
    }

    /// The loop's end-of-iteration reconciliation, without waiting on the
    /// engine: nothing while a read is in flight, otherwise the next owed
    /// read is issued.
    pub(in crate::app) async fn settle_step(&mut self, now: Instant) {
        if self.settle_op.is_some() {
            return;
        }
        self.start_settle(now).await;
    }

    /// Issues the first owed and due read — in the order, and under the
    /// gates, of [`Self::settle_with_engine_at`] — and keeps it in flight.
    /// When none is owed, the catalogue refreshes run as they always have.
    pub(in crate::app) async fn start_settle(&mut self, now: Instant) {
        if self.settle_op.is_some() || !self.engine_connected {
            return;
        }
        let op = if self.resync_owed(now) {
            self.issue_resync(now)
        } else if self.rehydrate_owed(now) {
            self.issue_rehydrate(now)
        } else if self.pending_messages_owed(now) {
            self.issue_pending_messages(now)
        } else {
            self.refresh_catalogues().await;
            return;
        };
        self.settle_op = Some(op);
    }

    /// Drops the read in flight without applying it: its answer belongs to a
    /// connection that is gone or about to be. The need it was serving is
    /// owed again, to whatever engine comes next.
    pub(in crate::app) fn abandon_settle(&mut self) {
        let Some(op) = self.settle_op.take() else { return };
        match op.context {
            SettleContext::State { .. } => {
                self.needs_resync = true;
                if self.view.is_resyncing() {
                    // As a failed read would: the gate opens, and what it held
                    // and continues from the cursor is applied in order.
                    let replay = self.view.abort_resync();
                    for frame in replay.frames {
                        self.dispatch_frame(frame);
                    }
                    if let Some((from, to)) = replay.gap {
                        self.on_events_lost(&format!(
                            "The engine's events {from}-{to} never arrived"
                        ));
                    }
                }
            }
            SettleContext::History { .. } => self.needs_rehydrate = true,
            SettleContext::PendingMessages => self.needs_pending_messages = true,
        }
    }
}
