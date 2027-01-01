//! Whether a run does only what the person asked for. The allow rules count for nothing else.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A turn that the person's own prompt started has one that is on, and it gives the same one to all that it
/// starts. So it ends for all of them at once when a text from somewhere else comes into one of them.
///
/// The default is off: a scheduled run, a restored task, a turn that the engine starts, and each path that says
/// nothing about it. Once off, it stays off. It lives in memory only, and no saved record has it.
#[derive(Debug, Clone, Default)]
pub struct OwnWork(Arc<AtomicBool>);

impl OwnWork {
    pub fn of_the_person() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    pub fn is_own(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// A text of somebody else came in.
    pub fn end(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
