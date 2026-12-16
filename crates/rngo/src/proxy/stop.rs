use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// A thread-safe handle for stopping a `Proxy`; once stopped, `send` sends nothing and any
/// realtime wait ends immediately. The proxy's owner still calls `finish`.
#[derive(Clone, Debug, Default)]
pub struct StopHandle(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    stopped: Mutex<bool>,
    changed: Condvar,
    processes: Mutex<Vec<u32>>,
}

impl StopHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self) {
        *self.lock() = true;
        self.0.changed.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        *self.lock()
    }

    /// Kills every setup process still running (services and steps, with their children) at once,
    /// e.g. before exiting on a second Ctrl-C, when the proxy won't get to stop them.
    pub fn kill_processes(&self) {
        for pid in self.processes().drain(..) {
            super::setup::kill_tree(pid, true);
        }
    }

    /// Blocks for up to `timeout`, returning early if stopped; returns whether it is stopped.
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> bool {
        let (guard, _) = self
            .0
            .changed
            .wait_timeout_while(self.lock(), timeout, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    /// Records a running setup process, so [`StopHandle::kill_processes`] can kill it.
    pub(crate) fn track(&self, pid: u32) {
        self.processes().push(pid);
    }

    /// Forgets a setup process that has exited.
    pub(crate) fn untrack(&self, pid: u32) {
        self.processes().retain(|&tracked| tracked != pid);
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        self.0
            .stopped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn processes(&self) -> MutexGuard<'_, Vec<u32>> {
        self.0
            .processes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
