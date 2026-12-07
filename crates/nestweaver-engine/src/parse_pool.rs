//! Dedicated rayon pool for the CPU-bound parse phase.
//!
//! Running the parse `par_iter` on rayon's global pool starves the daemon's
//! query serving, and its workers inherit the default scheduling priority,
//! which competes with the user's foreground work. A private pool keeps parse
//! work off the global pool and, on macOS, demotes its workers to
//! `QOS_CLASS_UTILITY` so the scheduler prefers foreground work (and the
//! power-efficient cores) for everything else. (macOS's CPU usage monitor is
//! per-thread and non-fatal, so this is about responsiveness, not about
//! avoiding a kill; see `cpu_throttle`.)

use std::sync::OnceLock;

static BACKGROUND_INDEX_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

/// Run `work` with the dedicated parse pool as the current rayon pool.
///
/// Pool construction is attempted once per process; if it fails (thread
/// spawn limits, sandboxing), `work` runs on rayon's global pool instead —
/// an index must never fail because the nice-to-have pool was unavailable.
pub fn install_parse_pool<F, R>(work: F) -> R
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    if BACKGROUND_INDEX_POOL
        .get()
        .and_then(Option::as_ref)
        .is_some_and(|pool| pool.current_thread_index().is_some())
    {
        return work();
    }
    match parse_pool() {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

pub(crate) fn install_background_index_pool<F, R>(work: F) -> anyhow::Result<R>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    match BACKGROUND_INDEX_POOL
        .get_or_init(|| build_utility_pool("nw-background-index", available_threads().min(2)))
    {
        Some(pool) => Ok(pool.install(work)),
        None => anyhow::bail!("could not start the automatic index preparation pool"),
    }
}

fn available_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn parse_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| build_utility_pool("nw-parse", available_threads()))
        .as_ref()
}

fn build_utility_pool(name: &'static str, threads: usize) -> Option<rayon::ThreadPool> {
    let builder = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(move |i| format!("{name}-{i}"));
    #[cfg(target_os = "macos")]
    let builder = builder.start_handler(|_| unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
    });
    builder.build().ok()
}

// `pthread_set_qos_class_self_np` is not exposed by the `libc` crate, and a
// `mach2` dependency for one constant is not worth it — declare it directly.
// Value from <sys/qos.h>: QOS_CLASS_UTILITY = 0x11 (note: 0x15 is
// QOS_CLASS_DEFAULT), relative priority 0 = class default.
#[cfg(target_os = "macos")]
const QOS_CLASS_UTILITY: u32 = 0x11;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_constructs_and_runs_named_workers() {
        // Construction must succeed on a normal unix dev/CI runner — if it
        // ever fails here, the graceful fallback in `install_parse_pool`
        // would silently hide a real environment problem.
        #[cfg(unix)]
        assert!(
            parse_pool().is_some(),
            "parse pool must construct on unix test runners"
        );
        if parse_pool().is_none() {
            return; // Non-unix fallback path: nothing further to assert.
        }
        // `install` runs the closure on an arbitrary pool worker.
        let name = install_parse_pool(|| std::thread::current().name().map(str::to_owned));
        assert!(
            name.as_deref().is_some_and(|n| n.starts_with("nw-parse-")),
            "closure must run on a named parse-pool worker, got {name:?}"
        );
    }

    #[test]
    fn install_returns_closure_result() {
        assert_eq!(install_parse_pool(|| 42), 42);
    }
}
