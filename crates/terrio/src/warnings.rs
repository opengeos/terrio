//! Warnings: problems that do not stop an operation but change its result, such as a CRS that
//! terrio reads but cannot represent. They are kept for the thread that raised them until taken
//! with [`take`], so that callers (the command line, the Python bindings) can report them.
//! Warnings are recorded on the thread that raises them. Workers must explicitly return their
//! warnings to the caller for reporting, as the streamed TIFF writer does when joined.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};

/// The most warnings kept: older ones are dropped.
const MAX: usize = 10_000;

#[derive(Default)]
struct WarningQueue {
    list: VecDeque<String>,
    seen: HashSet<String>,
}

impl WarningQueue {
    fn push(&mut self, message: String) {
        if self.seen.contains(&message) {
            return;
        }
        if self.list.len() == MAX
            && let Some(evicted) = self.list.pop_front()
        {
            self.seen.remove(&evicted);
        }
        self.seen.insert(message.clone());
        self.list.push_back(message);
    }

    fn take(&mut self) -> Vec<String> {
        self.seen.clear();
        self.list.drain(..).collect()
    }
}

thread_local! {
    static WARNINGS: RefCell<WarningQueue> = RefCell::new(WarningQueue::default());
}

/// Records a warning on this thread (once: a repeated one is not recorded again). A warning
/// raised while the thread's locals are destroyed (by a `Transformer` dropped from a caller's
/// `thread_local!`) is dropped: there is no list left to keep it, nor anyone to take it.
pub(crate) fn warn(message: String) {
    let _ = WARNINGS.try_with(|w| w.borrow_mut().push(message));
}

/// Takes the warnings recorded on this thread since the last call, including standalone CRS
/// grid diagnostics. Each queue retains its recording order; duplicate messages are combined.
/// Credential-bearing locations are redacted before delivering standalone CRS diagnostics.
///
/// ```
/// let _ = terrio::warnings::take(); // Nothing to report yet.
/// assert!(terrio::warnings::take().is_empty());
/// ```
pub fn take() -> Vec<String> {
    // Grid discovery records diagnostics directly in the standalone CRS engine.
    // Drain both queues so every public surface reports those refusals too.
    for message in terrio_crs::take_warnings() {
        warn(crate::vsi::redact_diagnostic_location(&message).into_owned());
    }
    WARNINGS.try_with(|w| w.borrow_mut().take()).unwrap_or_default()
}

/// Runs `f` and returns its result alongside the warnings recorded during `f` on this thread,
/// leaving any warnings already queued on this thread before `f` ran intact.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let prior = take();
    let out = f();
    let raised = take();
    for message in prior {
        warn(message);
    }
    (out, raised)
}
