//! Shared abort signal for playback runs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::playback::mutex_policy::lock_recoverable;

/// Abort flag of the current playback run, shared by every `Player` clone.
///
/// Each run owns a separate flag so a late abort of an old run can never stop a
/// newer one. The slot itself is shared, so any clone aborts the run that is
/// actually active rather than the one that was active when it was cloned.
#[derive(Debug, Clone, Default)]
pub(super) struct AbortSignal {
    current: Arc<Mutex<Arc<AtomicBool>>>,
}

impl AbortSignal {
    /// Install a fresh, unset flag for a new run and return it.
    pub(super) fn begin_run(&self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        *self.lock_current_recoverable() = flag.clone();
        flag
    }

    /// Set or clear the flag of the current run.
    pub(super) fn store(&self, value: bool, ordering: Ordering) {
        self.lock_current_recoverable().store(value, ordering);
    }

    /// Read the flag of the current run.
    #[cfg(test)]
    pub(super) fn load(&self, ordering: Ordering) -> bool {
        self.lock_current_recoverable().load(ordering)
    }

    /// Recoverable poison policy: the slot only holds a replaceable flag handle.
    fn lock_current_recoverable(&self) -> MutexGuard<'_, Arc<AtomicBool>> {
        lock_recoverable(
            &self.current,
            "player abort signal",
            "the slot only holds a replaceable flag handle",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_abort_the_run_started_by_another_clone() {
        let signal = AbortSignal::default();
        let clone = signal.clone();
        let run = signal.begin_run();
        clone.store(true, Ordering::SeqCst);
        assert!(run.load(Ordering::SeqCst));
    }

    #[test]
    fn new_run_does_not_clear_the_previous_abort() {
        let signal = AbortSignal::default();
        let first = signal.begin_run();
        signal.store(true, Ordering::SeqCst);
        let second = signal.begin_run();
        assert!(first.load(Ordering::SeqCst));
        assert!(!second.load(Ordering::SeqCst));
    }
}
