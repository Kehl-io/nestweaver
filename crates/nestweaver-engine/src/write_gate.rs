//! The single-writer gate, plus the metadata that makes waiting on it visible.
//!
//! KùzuDB allows one write transaction, so every writer in the process
//! serialises on one mutex. Before A3 that mutex was anonymous: a caller
//! blocked on it could not be counted (`queue_depth` reports index JOBS, not
//! RPCs) and could not be told what was in front of it, so `brain status`
//! reported `queue_depth: 0` while a command sat blocked for ten minutes.
//!
//! This lives in `nestweaver-engine` rather than in the daemon because the
//! daemon is not the only writer: the worker pool ([`crate::worker`]) and the
//! web admin API also take the lock. Homing the type here lets every one of
//! them stamp the holder, so `write_holder` is never empty while the lock is
//! genuinely held.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Log a waiting acquisition once it has been blocked this long. Nothing was
/// emitted for the 13 hours of the production incident; a single line per
/// blocked acquisition is proportionate.
const WRITE_WAIT_LOG_AFTER: Duration = Duration::from_secs(5);
const WRITE_WAIT_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// The process-wide write lock and its holder/waiter accounting.
///
/// Cheap to clone — every clone shares the same mutex, counter, and stamp.
#[derive(Clone)]
pub struct WriteGate {
    mutex: Arc<tokio::sync::Mutex<()>>,
    /// Callers blocked in `lock`/`blocking_lock`, excluding the holder.
    waiting: Arc<AtomicU32>,
    holder: Arc<std::sync::Mutex<Option<WriteHolder>>>,
}

#[derive(Clone, Copy)]
struct WriteHolder {
    what: &'static str,
    since: Instant,
}

impl std::fmt::Debug for WriteGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteGate")
            .field("waiting", &self.waiting.load(Ordering::Relaxed))
            .field("holder", &self.holder_snapshot().map(|(what, _)| what))
            .finish()
    }
}

impl Default for WriteGate {
    fn default() -> Self {
        Self::new()
    }
}

/// How often a cancellable waiter re-reads its flag. A wake from the gate
/// ends the park at once; this only bounds how stale a cancel can be.
const CANCEL_POLL: Duration = Duration::from_millis(25);

/// Wakes the thread parked in `blocking_lock_cancellable`.
struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// RAII counter for a caller blocked on the gate. A guard rather than a bare
/// increment so a client that disconnects mid-wait (dropping the handler
/// future) still decrements.
struct WaitTicket(Arc<AtomicU32>);

impl WaitTicket {
    fn new(counter: &Arc<AtomicU32>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(counter))
    }
}

impl Drop for WaitTicket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Held write lock. Clears the holder stamp on drop, including on cancellation
/// and on unwind.
pub struct WriteLease {
    holder: Arc<std::sync::Mutex<Option<WriteHolder>>>,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for WriteLease {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.holder.lock() {
            *slot = None;
        }
    }
}

impl WriteGate {
    pub fn new() -> Self {
        Self::from_mutex(Arc::new(tokio::sync::Mutex::new(())))
    }

    /// Wrap an existing write mutex. Used by tests that want to hold the raw
    /// mutex and observe the gate.
    pub fn from_mutex(mutex: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            mutex,
            waiting: Arc::new(AtomicU32::new(0)),
            holder: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The underlying mutex. Only for tests that need to hold the raw lock;
    /// production writers must go through [`Self::lock`] or
    /// [`Self::blocking_lock`] so the holder is stamped.
    pub fn mutex(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.mutex)
    }

    /// Acquire the write lock for `what`, counting the wait and stamping the
    /// holder. This adds accounting, never a timeout: it waits as long as the
    /// previous holder takes.
    pub async fn lock(&self, what: &'static str) -> WriteLease {
        let guard = match Arc::clone(&self.mutex).try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                let ticket = WaitTicket::new(&self.waiting);
                let blocked_on = self.holder_snapshot();
                let waited_since = Instant::now();
                tracing::debug!(
                    what,
                    blocked_on = blocked_on.as_ref().map(|(name, _)| name.as_str()),
                    "writer is waiting for the write lock"
                );
                let waiting = Arc::clone(&self.mutex).lock_owned();
                tokio::pin!(waiting);
                let guard = loop {
                    tokio::select! {
                        guard = &mut waiting => break guard,
                        _ = tokio::time::sleep(WRITE_WAIT_REPORT_INTERVAL) => {
                            let holder = self.holder_snapshot();
                            tracing::warn!(what, waited_secs = waited_since.elapsed().as_secs(),
                                holder = ?holder, "still waiting for write gate");
                        }
                    }
                };
                Self::log_wait(what, waited_since, blocked_on);
                drop(ticket);
                guard
            }
        };
        self.stamp(what, guard)
    }

    /// [`Self::lock`] for callers that acquire from inside `spawn_blocking` or
    /// a dedicated thread. Same accounting; must not run on a runtime worker
    /// thread.
    pub fn blocking_lock(&self, what: &'static str) -> WriteLease {
        let guard = match Arc::clone(&self.mutex).try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                let ticket = WaitTicket::new(&self.waiting);
                let blocked_on = self.holder_snapshot();
                let waited_since = Instant::now();
                // A diagnostic helper waits on a condvar so acquisition is
                // still unbounded and cancellation wakes it immediately. This
                // path also works on threads with no Tokio timer context.
                let done = (std::sync::Mutex::new(false), std::sync::Condvar::new());
                let guard = std::thread::scope(|scope| {
                    scope.spawn(|| {
                        let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !*finished {
                            let (next, timeout) = done.1.wait_timeout(finished, WRITE_WAIT_REPORT_INTERVAL)
                                .unwrap_or_else(|e| e.into_inner());
                            finished = next;
                            if timeout.timed_out() && !*finished {
                                tracing::warn!(what, waited_secs = waited_since.elapsed().as_secs(),
                                    holder = ?self.holder_snapshot(), "still waiting for write gate");
                            }
                        }
                    });
                    let guard = Arc::clone(&self.mutex).blocking_lock_owned();
                    *done.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    done.1.notify_all();
                    guard
                });
                Self::log_wait(what, waited_since, blocked_on);
                drop(ticket);
                guard
            }
        };
        self.stamp(what, guard)
    }

    /// [`Self::blocking_lock`] that gives up as soon as `cancel` is set
    /// (nw-977). Returns `None` without ever holding the gate when the flag is
    /// set before, during or at the end of the wait: a lease is returned only
    /// for a request still wanted at the instant it is granted.
    ///
    /// The wait keeps its place in the mutex's FIFO queue (the same acquire
    /// future is polled until it resolves or is dropped), so a cancellable
    /// waiter is neither starved nor able to barge ahead of earlier writers.
    /// Dropping the future on cancellation leaves the queue and returns any
    /// permit already assigned to it; the wait ticket drops with it. The flag
    /// is polled every [`CANCEL_POLL`], never while the lease is held.
    pub fn blocking_lock_cancellable(
        &self,
        what: &'static str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<WriteLease> {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let guard = match Arc::clone(&self.mutex).try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                let ticket = WaitTicket::new(&self.waiting);
                let blocked_on = self.holder_snapshot();
                let waited_since = Instant::now();
                let mut acquire = std::pin::pin!(Arc::clone(&self.mutex).lock_owned());
                let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
                let mut context = std::task::Context::from_waker(&waker);
                let mut next_report = WRITE_WAIT_REPORT_INTERVAL;
                let guard = loop {
                    if let std::task::Poll::Ready(guard) = acquire.as_mut().poll(&mut context) {
                        break guard;
                    }
                    if cancel.load(Ordering::Acquire) {
                        // `acquire` and `ticket` drop here: out of the queue.
                        return None;
                    }
                    if waited_since.elapsed() >= next_report {
                        next_report += WRITE_WAIT_REPORT_INTERVAL;
                        tracing::warn!(what, waited_secs = waited_since.elapsed().as_secs(),
                            holder = ?self.holder_snapshot(), "still waiting for write gate");
                    }
                    std::thread::park_timeout(CANCEL_POLL);
                };
                Self::log_wait(what, waited_since, blocked_on);
                drop(ticket);
                guard
            }
        };
        if cancel.load(Ordering::Acquire) {
            // Granted, but the request was cancelled meanwhile: hand it back
            // before stamping so nothing ever observes this caller as holder.
            drop(guard);
            return None;
        }
        Some(self.stamp(what, guard))
    }

    fn log_wait(what: &'static str, waited_since: Instant, blocked_on: Option<(String, Duration)>) {
        let waited = waited_since.elapsed();
        if waited >= WRITE_WAIT_LOG_AFTER {
            tracing::info!(
                what,
                waited_seconds = waited.as_secs(),
                blocked_on = blocked_on.as_ref().map(|(name, _)| name.as_str()),
                "writer acquired the write lock after waiting"
            );
        }
    }

    fn stamp(&self, what: &'static str, guard: tokio::sync::OwnedMutexGuard<()>) -> WriteLease {
        if let Ok(mut slot) = self.holder.lock() {
            *slot = Some(WriteHolder {
                what,
                since: Instant::now(),
            });
        }
        WriteLease {
            holder: Arc::clone(&self.holder),
            _guard: guard,
        }
    }

    /// Callers blocked on the gate right now, excluding the holder.
    pub fn waiting(&self) -> u32 {
        self.waiting.load(Ordering::Relaxed)
    }

    /// `(what holds it, how long it has held it)`, or `None` when free.
    pub fn holder_snapshot(&self) -> Option<(String, Duration)> {
        self.holder
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .map(|held| (held.what.to_string(), held.since.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_free_gate_reports_no_holder_and_no_waiters() {
        let gate = WriteGate::new();
        assert_eq!(gate.waiting(), 0);
        assert!(gate.holder_snapshot().is_none());
    }

    /// Spin (bounded) until `gate` reports `n` waiters.
    fn wait_for_waiters(gate: &WriteGate, n: u32) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while gate.waiting() != n {
            assert!(Instant::now() < deadline, "waiters never reached {n}");
            std::thread::yield_now();
        }
    }

    /// nw-977: a cancel during the wait ends it without ever holding the gate,
    /// leaves the queue, and leaves the gate usable.
    #[test]
    fn a_cancelled_waiter_returns_none_leaves_the_queue_and_never_holds_the_gate() {
        let gate = WriteGate::new();
        let held = gate.blocking_lock("holder");
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter = {
            let (gate, cancel) = (gate.clone(), Arc::clone(&cancel));
            std::thread::spawn(move || gate.blocking_lock_cancellable("waiter", &cancel).is_some())
        };
        wait_for_waiters(&gate, 1);
        cancel.store(true, Ordering::Release);
        assert!(!waiter.join().unwrap(), "a cancelled wait yields no lease");
        assert_eq!(gate.waiting(), 0, "the cancelled waiter left the queue");
        assert_eq!(
            gate.holder_snapshot().map(|(what, _)| what),
            Some("holder".to_string())
        );
        drop(held);
        let lease = gate.blocking_lock("next");
        assert_eq!(
            gate.holder_snapshot().map(|(what, _)| what),
            Some("next".to_string()),
            "the gate is usable after a cancelled waiter"
        );
        drop(lease);
    }

    /// nw-977: an uncancelled waiter is woken by the release and gets the gate.
    #[test]
    fn an_uncancelled_cancellable_waiter_acquires_when_the_gate_frees() {
        let gate = WriteGate::new();
        let held = gate.blocking_lock("holder");
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter = {
            let (gate, cancel) = (gate.clone(), Arc::clone(&cancel));
            std::thread::spawn(move || gate.blocking_lock_cancellable("waiter", &cancel).is_some())
        };
        wait_for_waiters(&gate, 1);
        drop(held);
        assert!(waiter.join().unwrap());
        assert_eq!(gate.waiting(), 0);
        assert!(
            gate.holder_snapshot().is_none(),
            "lease dropped by the thread"
        );
    }

    /// nw-977: the grant-then-cancel branch. The flag is set and the holder
    /// released back to back, so the parked waiter is granted the gate with
    /// the flag already set (the waiter may instead see the flag first on its
    /// periodic wake; both outcomes must be identical): it gets no lease,
    /// leaves no count, never shows as holder, and the gate is immediately
    /// free.
    #[test]
    fn a_waiter_granted_the_gate_after_its_cancel_hands_it_back_unstamped() {
        for _ in 0..20 {
            let gate = WriteGate::new();
            let held = gate.blocking_lock("holder");
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let waiter = {
                let (gate, cancel) = (gate.clone(), Arc::clone(&cancel));
                std::thread::spawn(move || {
                    gate.blocking_lock_cancellable("waiter", &cancel).is_some()
                })
            };
            wait_for_waiters(&gate, 1);
            cancel.store(true, Ordering::Release);
            drop(held);
            assert!(!waiter.join().unwrap(), "a cancelled grant yields no lease");
            assert_eq!(gate.waiting(), 0);
            assert!(
                gate.holder_snapshot().is_none(),
                "the cancelled caller was never stamped as holder"
            );
            let lease = Arc::clone(&gate.mutex())
                .try_lock_owned()
                .expect("the handed-back gate is free at once");
            drop(lease);
        }
    }

    /// nw-977: a middle waiter cancelling must not lose the wake-up of the
    /// waiters behind it. The gate counts a waiter before it joins the queue,
    /// so the order two uncancelled waiters acquire in is not asserted here;
    /// only that the cancelled one leaves, nobody is handed the gate by the
    /// cancel, and both successors acquire once the holder releases.
    #[test]
    fn a_cancelled_middle_waiter_leaves_and_both_successors_acquire() {
        let gate = WriteGate::new();
        let held = gate.blocking_lock("holder");
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acquired = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let middle = {
            let (gate, cancel) = (gate.clone(), Arc::clone(&cancel));
            std::thread::spawn(move || gate.blocking_lock_cancellable("w1", &cancel).is_some())
        };
        wait_for_waiters(&gate, 1);
        let second = {
            let (gate, acquired) = (gate.clone(), Arc::clone(&acquired));
            std::thread::spawn(move || {
                let _lease = gate.blocking_lock("w2");
                acquired.lock().unwrap().push("w2");
            })
        };
        wait_for_waiters(&gate, 2);
        let third = {
            let (gate, acquired) = (gate.clone(), Arc::clone(&acquired));
            std::thread::spawn(move || {
                let _lease = gate.blocking_lock("w3");
                acquired.lock().unwrap().push("w3");
            })
        };
        wait_for_waiters(&gate, 3);

        cancel.store(true, Ordering::Release);
        assert!(
            !middle.join().unwrap(),
            "the cancelled waiter gets no lease"
        );
        wait_for_waiters(&gate, 2);
        assert_eq!(
            gate.holder_snapshot().map(|(what, _)| what),
            Some("holder".to_string()),
            "the cancel did not hand the gate to anyone"
        );
        drop(held);
        second.join().unwrap();
        third.join().unwrap();
        let mut acquired = acquired.lock().unwrap().clone();
        acquired.sort_unstable();
        assert_eq!(acquired, vec!["w2", "w3"], "both successors acquired");
        assert_eq!(gate.waiting(), 0, "no stuck waiter count");
        assert!(gate.holder_snapshot().is_none());
    }

    /// nw-977: a flag set before the call never takes even a free gate, and a
    /// free gate with the flag unset is taken immediately.
    #[test]
    fn a_preset_flag_never_takes_a_free_gate() {
        let gate = WriteGate::new();
        let cancel = std::sync::atomic::AtomicBool::new(true);
        assert!(gate.blocking_lock_cancellable("w", &cancel).is_none());
        assert!(gate.holder_snapshot().is_none());
        cancel.store(false, Ordering::Release);
        assert!(gate.blocking_lock_cancellable("w", &cancel).is_some());
    }

    #[tokio::test]
    async fn a_blocked_caller_is_counted_and_the_holder_is_named() {
        let gate = WriteGate::new();
        let held = gate.lock("embed").await;
        assert_eq!(
            gate.holder_snapshot().map(|(what, _)| what),
            Some("embed".to_string())
        );

        let waiter_gate = gate.clone();
        let waiter = tokio::spawn(async move {
            let lease = waiter_gate.lock("index_repo").await;
            drop(lease);
        });
        while gate.waiting() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            gate.waiting(),
            1,
            "a blocked writer must not report as zero"
        );

        drop(held);
        waiter.await.expect("waiter completes");
        assert_eq!(gate.waiting(), 0);
        assert!(gate.holder_snapshot().is_none(), "the stamp must clear");
    }

    /// The whole point of homing this in the engine: the worker pool and the
    /// web admin API acquire it too, and a status reader must never see an
    /// empty holder while the lock is genuinely held.
    #[tokio::test]
    async fn a_non_rpc_writer_is_named_just_like_an_rpc_one() {
        let gate = WriteGate::new();
        let worker_gate = gate.clone();
        let held = tokio::task::spawn_blocking(move || worker_gate.blocking_lock("worker_commit"))
            .await
            .expect("blocking acquire");
        assert_eq!(
            gate.holder_snapshot().map(|(what, _)| what),
            Some("worker_commit".to_string()),
        );
        drop(held);
        assert!(gate.holder_snapshot().is_none());
    }

    /// A future dropped while blocked must not leak a phantom waiter — that
    /// would make `write_queue_depth` drift upward forever.
    #[tokio::test]
    async fn a_cancelled_waiter_does_not_leak_the_count() {
        let gate = WriteGate::new();
        let held = gate.lock("embed").await;
        let waiter_gate = gate.clone();
        let waiter = tokio::spawn(async move {
            let _lease = waiter_gate.lock("index_repo").await;
        });
        while gate.waiting() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        waiter.abort();
        let _ = waiter.await;
        // The abort drops the waiting future; the ticket must have gone with it.
        for _ in 0..100 {
            if gate.waiting() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(gate.waiting(), 0, "a cancelled waiter must be decremented");
        drop(held);
    }
}
