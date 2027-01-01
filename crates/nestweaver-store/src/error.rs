use std::path::{Path, PathBuf};

use thiserror::Error;

/// Why an in-flight query was cancelled.
///
/// A cancelled computation is *incomplete*, not empty: it must propagate as a
/// distinct error and must never be treated as a legitimate result (or cached).
///
/// Both cancel triggers (query timeout and client disconnect) share a single
/// cooperative `AtomicBool`, which cannot carry a reason — so the leaf always
/// reports `Timeout`. On a client disconnect the request future is dropped
/// before any error is observed, so no distinct reason is needed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// The per-tool query deadline fired (or the shared flag was tripped).
    Timeout,
}

impl std::fmt::Display for CancelReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CancelReason::Timeout => write!(f, "timeout"),
        }
    }
}

/// What KIND of corruption the storage engine reported.
///
/// nw-346. Before this existed, every corruption decision in the product was a
/// substring match on the engine's English prose: seven classifiers across
/// three crates, ~15 phrases, zero types. `From<lbug::Error>` collapsed every
/// engine failure into [`StoreError::Database`], so the one frame that
/// provably held an engine error threw that fact away and each consumer
/// re-derived it — from different substrings of different messages, which is
/// how one condition ended up with three mutually contradictory remedies
/// (nw-332).
///
/// The set is deliberately CLOSED and deliberately small. Each variant exists
/// because it wants a DIFFERENT remedy; a distinction that does not change the
/// advice does not belong here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorruptionKind {
    /// The write-ahead log exists but its records cannot be read
    /// ("Corrupted wal file. Read out invalid WAL record type."). The database
    /// FILE is typically intact — this is the shape a five-artifact move-aside
    /// recovered in the nw-332 outage — so it must never inherit the
    /// "delete this database" remedy.
    WalUnreadable,
    /// The log is readable and simply has not been replayed, which a read-only
    /// open can never do. Recoverable by opening read-write.
    WalUnreplayed,
    /// The engine's catalog points past the end of the file. Nothing that runs
    /// later lengthens a truncated file.
    FileTruncated,
    /// The vendored C++ tripped one of its own invariants and unwound rather
    /// than faulting, so `open_crash_guard` never sees it.
    EngineAssertion,
    /// Corruption we could not name.
    ///
    /// LOAD-BEARING. It is what an unrecognised engine phrase becomes once
    /// context establishes corruption, so a wording change upstream degrades
    /// to "corruption, kind unknown" rather than silently reclassifying a
    /// corrupt database as a generic error with no remedy at all.
    Unclassified,
}

impl std::fmt::Display for CorruptionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            CorruptionKind::WalUnreadable => "unreadable write-ahead log",
            CorruptionKind::WalUnreplayed => "unreplayed write-ahead log",
            CorruptionKind::FileTruncated => "truncated database file",
            CorruptionKind::EngineAssertion => "storage engine assertion",
            CorruptionKind::Unclassified => "unclassified corruption",
        };
        f.write_str(name)
    }
}

/// The sentence the store attaches when it DECLINES to call a write-ahead log
/// corrupt because a live writer holds the database's write lease.
///
/// nw-404. Three jobs, which is why it is a `const` and not an inline
/// `format!`:
///
/// 1. It is the operator-facing disclosure. It says who to blame (another
///    process) and what to do (nothing — retry).
/// 2. It satisfies [`StoreError::is_lock_contention`] verbatim ("another
///    process holds"), so every consumer that already tells "someone holds it"
///    from "it is damaged" — `repair_open_failure`, `daemon_held_store_error` —
///    gets the right answer with no new predicate. nw-346 built that
///    distinction; this case simply never reached it.
/// 3. It is the SENTINEL [`classify_engine_corruption`] looks for. The engine's
///    verbatim words are preserved beside it (a paraphrase at this boundary is
///    the nw-332 regression), and those words still say "corrupted wal" — so
///    without the sentinel the prose-fallback classifier in `into_diagnostic`
///    (`src/main.rs`, which re-classifies the RENDERED error when no type
///    survived) would re-derive `WalUnreadable` from our own disclosure and
///    print the move-aside runbook anyway. Evidence and veto have to travel
///    together.
///
/// This phrase is NOT exclusive to this crate, which is why the sentinel is
/// scoped to the unreadable-WAL arm and not to the whole classifier: the
/// daemon's boot refusal (`server.rs`) and `require_exclusive_store_access`
/// (`src/main.rs`, when the probe cannot name the holder) both emit it verbatim,
/// and neither has established anything about a write-ahead log. A sentinel that
/// short-circuited the whole classifier would let either of them suppress a
/// truncated file or an engine assertion reported in the same error chain.
pub const LIVE_WRITER_DISCLOSURE: &str = "another process holds the write lease";

/// Diagnostic code carried by [`StoreError::RebuildRequired`].
///
/// It lives in the error's own `Display` as well as in the CLI diagnostic, so
/// every surface that only relays error TEXT (the MCP and web error envelopes,
/// a daemon status line, a log) still names the condition and the remedy.
pub const DB_REBUILD_REQUIRED_CODE: &str = "nestweaver::db_rebuild_required";

/// The remedy [`StoreError::RebuildRequired`] names when the caller cannot
/// supply the concrete configuration path. The CLI renders a concrete command.
pub const DB_REBUILD_REQUIRED_REMEDY: &str = concat!(
    "stop the daemon, then run ",
    "`nestweaver publication rebuild --config <instance.toml>`. ",
    "The rebuild builds a new database beside this one and switches to it only after it ",
    "validates; this file is left exactly as it is"
);

/// A checkpoint failure the storage engine reports that is NOT corruption.
///
/// LadybugDB 0.21 added two messages whose remedies are the opposite of the
/// corrupt-log runbook: following that runbook (moving the log files aside)
/// would discard committed transactions in both cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointFailure {
    /// The transaction COMMITTED and is durable; only the checkpoint after it
    /// failed. Upstream `WAL::rotateForCheckpoint` (`src/storage/wal/wal.cpp`)
    /// refuses to rotate while a frozen log from an earlier interrupted
    /// checkpoint is still on disk ("the frozen WAL of an earlier checkpoint is
    /// still pending. Reopen the database to recover it."), and
    /// `TransactionManager::commit` (`src/transaction/transaction_manager.cpp`)
    /// wraps any post-commit checkpoint failure in "Transaction committed
    /// successfully, but the post-commit checkpoint failed. The committed data
    /// is durable and will be recovered on restart". Retrying the write would
    /// apply it twice; the fix is to reopen the database so recovery finishes
    /// the pending checkpoint.
    CommittedCheckpointDeferred,
    FrozenWalPending,
    ForcedCheckpointFailed,
    WalPoisoned,
    /// Recovery replayed a frozen log and then failed to finish the checkpoint
    /// the crash interrupted. Upstream `WALReplayer::completeInterruptedCheckpoint`
    /// (`src/storage/wal/wal_replayer.cpp`) raises "Failed while completing an
    /// interrupted checkpoint during recovery: <cause>" around ANY exception.
    /// The frozen log stays on disk and the next writable open retries it. It
    /// is reported as a resource problem only when the cause says so (see
    /// [`recovery_checkpoint_disclosure`]); it never reaches the corrupt-log
    /// runbook, whose move-aside would discard committed records.
    RecoveryCheckpointInterrupted,
}

const RECOVERY_CHECKPOINT_INTERRUPTED: &str =
    "failed while completing an interrupted checkpoint during recovery";
pub(crate) const POST_COMMIT_CHECKPOINT_FAILED: &str =
    "transaction committed successfully, but the post-commit checkpoint failed";
pub(crate) const FORCED_CHECKPOINT_FAILED: &str =
    "transaction committed successfully, but the checkpoint it requires failed";
const WAL_POISONED: &str = "refuses further writes until restart";
pub(crate) const FROZEN_WAL_STILL_PENDING: &str =
    "frozen wal of an earlier checkpoint is still pending";

/// Recovery failures have their own remedy even when their inner cause mentions
/// a poisoned or frozen write-ahead log. Poison takes precedence over a forced checkpoint.
pub fn classify_checkpoint_failure(message: &str) -> Option<CheckpointFailure> {
    let lower = message.to_lowercase();
    if lower.contains(RECOVERY_CHECKPOINT_INTERRUPTED) {
        Some(CheckpointFailure::RecoveryCheckpointInterrupted)
    } else if lower.contains(WAL_POISONED) {
        Some(CheckpointFailure::WalPoisoned)
    } else if lower.contains(FORCED_CHECKPOINT_FAILED) {
        Some(CheckpointFailure::ForcedCheckpointFailed)
    } else if lower.contains(FROZEN_WAL_STILL_PENDING) {
        Some(CheckpointFailure::FrozenWalPending)
    } else if lower.contains(POST_COMMIT_CHECKPOINT_FAILED) {
        Some(CheckpointFailure::CommittedCheckpointDeferred)
    } else {
        None
    }
}

/// True when the cause wrapped by a recovery-checkpoint failure is a resource
/// shortage, by the engine's exact wording: buffer-pool exhaustion
/// ("Buffer manager exception: Unable to allocate memory! The buffer pool is
/// full ...", `MemoryManager::mallocBuffer` in
/// `src/storage/buffer_manager/memory_manager.cpp`) or a full disk (the
/// POSIX `ENOSPC` text, "No space left on device").
fn is_resource_exhaustion(detail: &str) -> bool {
    let lower = detail.to_lowercase();
    lower.contains("buffer pool is full")
        || lower.contains("unable to allocate memory")
        || lower.contains("no space left on device")
}

/// The disclosure attached to [`CheckpointFailure::RecoveryCheckpointInterrupted`]
/// at the open funnel.
///
/// `WALReplayer::completeInterruptedCheckpoint` wraps ANY exception, so a
/// resource problem is claimed only when the wrapped cause says so (see
/// [`is_resource_exhaustion`]); anything else is relayed as it is, without a
/// verdict. Either way the move-aside is forbidden: the frozen log holds
/// committed transactions the checkpoint has not applied yet.
pub fn recovery_checkpoint_disclosure(db_path: &Path, detail: &str) -> String {
    if is_resource_exhaustion(detail) {
        format!(
            "the storage engine replayed the write-ahead log of {} but could not finish \
             the checkpoint a crash interrupted, because it ran out of a resource (disk \
             space or buffer pool). Nothing was discarded: the frozen log stays on disk \
             and the next read-write open retries it. Free disk space on that volume or \
             raise NESTWEAVER_LBUG_BUFFER_POOL_BYTES, then open the database again. Do NOT \
             move the write-ahead log files aside; that discards committed transactions. \
             The storage engine's own words: {detail}",
            db_path.display()
        )
    } else {
        format!(
            "the storage engine replayed the write-ahead log of {} but could not finish \
             the checkpoint a crash interrupted. The frozen log stays on disk and the next \
             read-write open retries it. Do NOT move the write-ahead log files aside; they \
             hold committed transactions the checkpoint has not applied. The storage \
             engine's own words: {detail}",
            db_path.display()
        )
    }
}

/// Replace any absolute path into a Rust build tree with the crate it points
/// at, so a message the storage engine wrote with `__FILE__` cannot ship a
/// developer's home directory to a user.
///
/// nw-285: a mid-file corruption surfaced as
/// `Assertion failed in file "/Users/<name>/.cargo/registry/src/index.crates.io-<hash>/lbug-0.19.1/lbug-src/src/storage/table/column.cpp" on line 289: ...`.
/// lbug is built from source in the cargo registry and `ASSERT` interpolates
/// `__FILE__`, so the absolute build path is baked into the binary and printed
/// verbatim. The username in it is the part that must never leave the machine.
///
/// This is the single implementation. The CLI's `into_diagnostic` runs it on
/// every classified error; call sites that interpolate a [`StoreError`] onto
/// stderr or tracing without going through that funnel must call this too —
/// otherwise a warning can leak the path the diagnostic later redacts (the
/// ranking-sidecar refusal on a corrupt graph is that hole).
pub fn redact_build_paths(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find("/.cargo/registry/") {
        // Walk back to the start of the absolute path so the home prefix goes
        // with it, not just the registry tail.
        let head = &rest[..at];
        let start = head
            .rfind(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .map_or(0, |i| i + 1);
        out.push_str(&head[..start]);
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '"')
            .unwrap_or(tail.len());
        // Keep the crate-relative remainder: it is the only diagnostic part.
        let path = &tail[..end];
        let short = path
            .split("/index.crates.io-")
            .nth(1)
            .and_then(|s| s.split_once('/'))
            .map_or("<dependency source>", |(_, rel)| rel);
        out.push_str("<dep>/");
        out.push_str(short);
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Path of the write-lease file for `db_path` — `<db>.write.lock`.
///
/// nw-404. The canonical candidate delegates to the authoritative store-level
/// derivation so acquisition and diagnostics cannot drift. The caller also
/// checks a literal candidate, preserving detection of a non-cooperating lease
/// held under a symlink spelling.
fn write_lease_path(db_path: &Path) -> PathBuf {
    crate::write_lease::write_lease_path(db_path)
}

/// Every name a lease for `db_path` could be held under, most-canonical first.
///
/// nw-404. `write_lease_path` canonicalises and so does the daemon's
/// `acquire_db_write_lease`, but neither can be sure the other resolved the same
/// spelling — a `--db` reached through a symlink, or a path whose parent did not
/// exist when one of them looked, resolves differently. Asking about both names
/// costs one extra `open` on a path that already ended in an error and removes
/// the whole class of "the lease WAS held, under the other name".
///
/// Extracted from [`live_writer_holds_write_lease`] so the `flock` probe and the
/// self-ownership latch below cannot disagree about WHICH file they are talking
/// about: a latch registered under one spelling and probed under the other would
/// be a latch that silently does nothing.
fn write_lease_path_candidates(db_path: &Path) -> Vec<PathBuf> {
    let canonical = write_lease_path(db_path);
    let mut literal = db_path.to_path_buf().into_os_string();
    literal.push(".write.lock");
    let literal = PathBuf::from(literal);
    if literal == canonical {
        vec![canonical]
    } else {
        vec![canonical, literal]
    }
}

/// The lease files THIS process is holding, counted.
///
/// nw-404 (review defect 1). `flock` conflicts between open file DESCRIPTIONS,
/// not processes: a second descriptor opened by the SAME process conflicts
/// exactly as a stranger's would. So the probe below answers "a live writer
/// holds this" to the holder ITSELF, and there is no kernel question that can
/// tell the two apart — `flock` records no owner, and `F_GETLK` cannot see
/// `flock` locks at all. (`/proc/locks` can, on Linux only, which leaves the
/// hazard live on macOS.) The only way to know is to remember.
///
/// `nestweaver brain reindex-search` is exactly the shape that goes wrong: it
/// takes the write lease and THEN does a read-only `open_store`. Against a
/// genuinely damaged WAL the un-latched probe suppresses `db_wal_corrupt` and
/// blames "another process" — which is precisely the failure the `db_wal_corrupt`
/// docblock in `src/main.rs` already records against `repair`: "naming a process
/// that does not exist".
///
/// Keyed by LEASE FILE, not by a process-wide boolean, which is deliberate and
/// buys two things the daemon's `LOCAL_STORE_WRITE_LOCK_HELD` boolean cannot:
/// holding a lease on database A never suppresses a corruption verdict for
/// database B, and tests that set the latch do not race their siblings, because
/// each one keys on its own tempdir. (`lifecycle::db_write_lock_probe` had to be
/// split apart to be testable for want of that property; 2 failures in 60 runs.)
///
/// Counted rather than flagged so nested or repeated leases on one database
/// release in any order without the last drop clearing a claim someone else
/// still holds.
static SELF_HELD_WRITE_LEASES: std::sync::Mutex<std::collections::BTreeMap<PathBuf, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The latch registry, tolerating poisoning.
///
/// A panic elsewhere must not turn this into a panic on the CORRUPTION-REPORTING
/// path: `into_inner` keeps the map (whose invariant is a count, not something a
/// half-finished mutation can break) rather than unwinding inside an error
/// classifier that is already handling a failure.
fn self_held_write_leases()
-> std::sync::MutexGuard<'static, std::collections::BTreeMap<PathBuf, usize>> {
    SELF_HELD_WRITE_LEASES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Proof that THIS process holds the write lease on a database, for as long as
/// this value lives.
///
/// nw-404. Registered by [`note_self_held_write_lease`] and cleared on drop, so
/// the latch cannot outlive the lease it describes — a stale `true` here would
/// suppress a genuine corruption report forever, which is the failure mode with
/// the worse ending.
#[must_use = "the latch must live as long as the lease does; dropping it \
              immediately re-arms the writer-liveness veto against this \
              process's own lease, which is the defect it exists to remove"]
#[derive(Debug)]
pub struct SelfHeldWriteLease {
    /// Every candidate spelling registered, so drop clears exactly what
    /// registration added.
    paths: Vec<PathBuf>,
}

impl Drop for SelfHeldWriteLease {
    fn drop(&mut self) {
        let mut held = self_held_write_leases();
        for path in &self.paths {
            match held.get_mut(path) {
                Some(count) if *count > 1 => *count -= 1,
                _ => {
                    held.remove(path);
                }
            }
        }
    }
}

/// Record that this process now holds the write lease on `db_path`.
///
/// nw-404. Call it at the moment the lease is TAKEN and keep the returned value
/// beside the lease — the two must have the same lifetime or the latch is
/// either useless (dropped early) or dangerous (dropped late).
///
/// The canonical producer in `write_lease` stores this guard directly in
/// `DbWriteLease`, after all OS locks are acquired. The mechanism lives beside
/// the classifier because the question it answers — "may I call this WAL
/// corrupt?" — is asked in this crate.
pub fn note_self_held_write_lease(db_path: &Path) -> SelfHeldWriteLease {
    let paths = write_lease_path_candidates(db_path);
    let mut held = self_held_write_leases();
    for path in &paths {
        *held.entry(path.clone()).or_insert(0) += 1;
    }
    drop(held);
    SelfHeldWriteLease { paths }
}

/// Does THIS process hold the write lease on `db_path`, as far as
/// [`note_self_held_write_lease`] has been told?
///
/// Answers only what was RECORDED. An unlatched lease reads `false`, which keeps
/// the pre-latch behaviour exactly — the veto stays armed — rather than
/// inventing a claim from a probe that cannot make it.
pub fn self_holds_write_lease(db_path: &Path) -> bool {
    let held = self_held_write_leases();
    write_lease_path_candidates(db_path)
        .iter()
        .any(|path| held.contains_key(path))
}

/// Is `lease_path` locked RIGHT NOW by a process that is still alive?
///
/// nw-404. The lease is an `flock`, and `flock` is the reason this is a proof
/// rather than an inference: the kernel drops it when the holder exits, so
/// there is no stale state to reap and no pid to check for liveness — a held
/// lock IS a live holder. That is the same property
/// `nestweaver_engine::index_publication::process_is_alive` reaches for by
/// checking `kill(pid, 0)` against the publication marker's recorded pid, with
/// the pid-reuse caveat removed because the kernel is doing the bookkeeping.
///
/// A SHARED probe, and it never creates the file. Both matter:
///
/// * `LOCK_SH` still conflicts with the holder's `LOCK_EX`, so `EWOULDBLOCK`
///   proves a writer holds it. Taking `LOCK_EX` to ask the same question would
///   make a concurrent `acquire_db_write_lease` fail with `Held` for the
///   microseconds we owned it — a probe that manufactures the contention it is
///   asking about.
/// * `create(false)`: an absent lease file is a real answer (nobody has ever
///   taken a lease on this database), and creating one would leave debris in
///   every directory a read-only open ever failed in.
///
/// It answers WHETHER, never WHOSE. `flock` conflicts per open file description,
/// so this returns `true` for a lease the CALLING process holds — see
/// [`SELF_HELD_WRITE_LEASES`], and never call this without asking the latch
/// first, or a self-held lease reads as a stranger's.
///
/// Only reached on the corruption branch of a failed open, so the shared lock
/// is held for microseconds on a path that already ended in an error.
#[cfg(unix)]
fn write_lease_is_held(lease_path: &Path) -> bool {
    use std::os::unix::io::AsRawFd;

    let Ok(file) = std::fs::OpenOptions::new().read(true).open(lease_path) else {
        // No lease file, or we cannot read it. Either way we have not PROVED a
        // live writer, and the counterweight says an unproved writer must not
        // suppress a genuine corruption report.
        return false;
    };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        // EWOULDBLOCK is the answer we came for. Anything else (EBADF, EINTR,
        // an unsupported filesystem) is "cannot tell", which is not proof.
        return std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock;
    }
    // We got the shared lock, so nobody held it exclusively. Release it at once
    // rather than waiting for the drop, so the window cannot outlive the answer.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    false
}

/// Non-unix fallback: there is no portable equivalent of the `flock` probe, so
/// we cannot PROVE a live writer and therefore never claim one.
///
/// Note which direction this fails in, because it is the opposite of
/// `process_is_alive`'s: that one returns `true` on non-unix so recovery
/// DECLINES. Here `true` would suppress every WAL-corruption report on the
/// platform, breaking the counterweight everywhere rather than in the one
/// contended case. `false` preserves the pre-nw-404 behaviour exactly.
#[cfg(not(unix))]
fn write_lease_is_held(_lease_path: &Path) -> bool {
    false
}

/// Is a live writer holding the write lease on `db_path` right now?
///
/// nw-404, the primitive the classifier consults before it is willing to call a
/// write-ahead log damaged.
///
/// "LIVE" and "WRITER" are both load-bearing, and the second one is what the
/// first version of this got wrong. `flock` conflicts per open file DESCRIPTION,
/// so the raw probe reports a conflict against a lease this very process holds —
/// it proves someone is writing, not that it is someone ELSE. A caller that took
/// the lease and then opened read-only (`brain reindex-search`) would therefore
/// have a genuine WAL corruption suppressed and be told to wait for a process
/// that does not exist. [`SELF_HELD_WRITE_LEASES`] is consulted FIRST, and only a
/// lease this process did not record can answer "another writer".
///
/// The canonical `acquire_db_write_lease` producer arms the latch directly and
/// the daemon delegates to it. The probe still asks about BOTH the canonicalised
/// and literal names: a non-cooperating lease held under either is a live writer,
/// and asking twice on an error path is free.
pub fn live_writer_holds_write_lease(db_path: &Path) -> bool {
    let candidates = write_lease_path_candidates(db_path);
    // The self-ownership latch, before any syscall. Cheap, and it is the only
    // question whose answer can distinguish "someone is writing" from "someone
    // ELSE is writing" — see `SELF_HELD_WRITE_LEASES` for why the kernel cannot.
    {
        let held = self_held_write_leases();
        if candidates.iter().any(|path| held.contains_key(path)) {
            return false;
        }
    }
    candidates.iter().any(|path| write_lease_is_held(path))
}

/// A condition that clears on its own and must never be reported as storage
/// corruption (V2).
///
/// QA on 12.1.0 saw `backlinks Home` fail once, during a watcher batch, with
/// "delete this database ... deterministic, not transient", and the immediate
/// retry succeed. Every condition below is a moment in another writer's life,
/// not a property of the file, so none of them may reach a remedy that tells
/// the operator to destroy data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientCondition {
    /// LadybugDB allows one write transaction; another connection held it.
    WriteTransactionCollision,
    /// An index or watcher publication was in flight, or was left dirty for
    /// the next publisher to recover.
    PublicationInProgress,
    /// The daemon was busy, saturated or slow to answer.
    DaemonBusy,
}

/// Recognise a [`TransientCondition`] in an error message, whatever wraps it.
pub fn classify_transient_condition(message: &str) -> Option<TransientCondition> {
    let lower = message.to_lowercase();
    if lower.contains("cannot start a new write transaction")
        || lower.contains("only one write transaction at a time")
    {
        return Some(TransientCondition::WriteTransactionCollision);
    }
    if lower.contains("index publication transient")
        || lower.contains("index publication is in flight")
        || lower.contains("dirty index publication")
        || lower.contains("overwrite a dirty publication")
    {
        return Some(TransientCondition::PublicationInProgress);
    }
    if lower.contains("daemon connected but unresponsive")
        || lower.contains("health check timed out")
        || lower.contains("may be wedged or saturated")
    {
        return Some(TransientCondition::DaemonBusy);
    }
    None
}

/// Classify an engine message into a [`CorruptionKind`], or `None` when it
/// describes an ordinary failure.
///
/// This is THE classifier. Every phrase in it was moved here verbatim from a
/// call site — `into_diagnostic`'s `engine_corruption` block and its WAL arm in
/// `src/main.rs`, and `daemon_held_store_error` — so the change is a
/// RELOCATION, not new logic. Adding a phrase anywhere else re-opens nw-346.
///
/// Order matters: `WalUnreadable` is tested before `WalUnreplayed` because the
/// nw-332 message ("Corrupted wal file. Read out invalid WAL record type.") is
/// about a log that cannot be READ, and answering it with "open read-write to
/// replay" is how the crash-restart loop starts.
///
/// PURE, and deliberately so: it decides from the MESSAGE alone, which is what
/// lets `into_diagnostic` re-run it over rendered prose when no type survived.
/// The writer-liveness question needs a database path, so it lives in
/// [`classify_engine_corruption_for_db`] — the variant the store's open funnel
/// calls, where a path is in hand.
pub fn classify_engine_corruption(message: &str) -> Option<CorruptionKind> {
    // LadybugDB 0.21: a committed-but-not-checkpointed write and a recovery
    // that ran out of resources are never corruption, whatever cause they
    // wrap. Moving the log aside would discard committed transactions.
    if classify_checkpoint_failure(message).is_some() {
        return None;
    }
    let lower = message.to_lowercase();
    // These signatures are unambiguous and must win before the deliberately
    // broad WAL heuristic below. A daemon-refusal path such as `/walnut/...`
    // plus the words "risk corruption" satisfies `wal && corrupt` without
    // saying anything about a log; if that prose shares an error chain with a
    // truncation or engine assertion, the definite verdict must survive the
    // live-writer sentinel.
    if lower.contains("outside the database file") {
        return Some(CorruptionKind::FileTruncated);
    }
    if lower.contains("assertion failed in file") {
        return Some(CorruptionKind::EngineAssertion);
    }
    // A bare C++ exception `what()` with no sentence in it. Matched both as the
    // raw engine text and as the already-Displayed `StoreError` prose, because
    // this arm is reached from both directions.
    if lower.starts_with("basic_string") || lower.contains("database error: basic_string") {
        return Some(CorruptionKind::EngineAssertion);
    }
    // V2: a write-transaction collision, a publication in flight or a busy
    // daemon is a moment in another writer's life, never a property of the
    // file. It suppresses only the HEURISTIC arms below (the WAL and
    // "may be corrupted" sentences), which such a moment can produce. It never
    // suppresses the definite verdicts above: a file shorter than its own
    // catalog or an engine assertion is not made healthy by a transient
    // phrase elsewhere in the chain (a timed-out health check, a refusal to
    // overwrite a dirty publication that wraps the real cause).
    if classify_transient_condition(message).is_some() {
        return None;
    }
    // LadybugDB 0.24's deserializer uses this bounds check for both graph
    // data and WAL records. Only an explicit replay error identifies the WAL.
    if lower.contains("corrupted data: read a length of ") && !lower.contains("cannot replay wal ")
    {
        return Some(CorruptionKind::Unclassified);
    }
    // The engine has at least TWO phrasings for an unreadable log and they do
    // not share a word order:
    //
    //   "Corrupted wal file. Read out invalid WAL record type."
    //   "Storage exception: Checksum verification failed, the WAL file is corrupted."
    //
    // The first came from the nw-332 outage. The SECOND was found by executing
    // the recovery runbook on a temp database — write garbage to `<db>.wal`
    // with no `<db>.shadow` beside it and every open reports it, no crash
    // required. A phrase list captured from one incident is a phrase list that
    // has seen one incident; this is the whole reason the classification lives
    // in one function with `Unclassified` underneath it.
    if lower.contains("corrupted wal") || (lower.contains("wal") && lower.contains("corrupt")) {
        // nw-404. The one exception to "decide from the message alone", and it
        // sits INSIDE this arm rather than above the whole function because the
        // phrase has THREE producers and only one of them proved anything:
        //
        //   * `StoreError::from_engine_message_for_db`, which writes it only
        //     after `live_writer_holds_write_lease` said yes — and which carries
        //     the engine's verbatim "corrupted wal" along with it, so without a
        //     veto here the prose fallback in `into_diagnostic` (which re-runs
        //     this classifier over the RENDERED error when no type survived)
        //     re-derives `WalUnreadable` from our own disclosure and prints the
        //     move-aside-your-WAL runbook against a healthy database the daemon
        //     is appending to. A verdict must not be overturned by the evidence
        //     it was careful to preserve;
        //   * the daemon's boot refusal in `server.rs`, which leads with
        //     "another process holds the write lease for {db}" and goes on to
        //     say the store risks "corruption" — proves nothing about a WAL
        //     and lands in this arm only because it says "corrupt" and a db path
        //     may contain "wal";
        //   * `require_exclusive_store_access` in `src/main.rs`, same shape,
        //     when the lock probe cannot name the holder and it falls back to
        //     the literal words "another process".
        //
        // Scoped to `WalUnreadable` — the only verdict a live append can make
        // ambiguous. As a whole-function short circuit (which is how this
        // shipped) any of those three sentences appearing anywhere in an error
        // chain also suppressed `FileTruncated`, `EngineAssertion` and
        // `Unclassified`, none of which a writer's liveness has any bearing on:
        // it traded nw-404's false alarm for a silent one, which is the trade
        // the whole item exists to refuse.
        if lower.contains(LIVE_WRITER_DISCLOSURE) {
            return None;
        }
        return Some(CorruptionKind::WalUnreadable);
    }
    if lower.contains("shadow pages") || (lower.contains("replay") && lower.contains("read-only")) {
        return Some(CorruptionKind::WalUnreplayed);
    }
    // LadybugDB 0.21 validates on-disk index and disk-array headers on open and
    // says so in one trailing sentence ("The database file may be corrupted.",
    // `hash_index_header.h`, `disk_array_collection.cpp`, `file_handle.h`),
    // where 0.20 dereferenced the garbage and faulted. The engine names no
    // finer cause, so neither does this.
    if lower.contains("database file may be corrupted") {
        return Some(CorruptionKind::Unclassified);
    }
    None
}

/// [`classify_engine_corruption`] for a caller that knows WHICH database
/// failed, with the writer-liveness veto nw-404 exists for.
///
/// THE BUG: a read-only open that meets a live writer's partially-appended WAL
/// tail gets "Corrupted wal file. Read out invalid WAL record type." from the
/// engine — the same sentence a genuinely damaged log produces. The pure
/// classifier cannot tell them apart, so it called a HEALTHY database corrupt
/// and the CLI printed a runbook telling the operator to move aside `.wal`,
/// `.wal.checkpoint`, `.shadow` and both `.checkpoint.*.lock` of a database the
/// daemon was actively appending to. Following it discards the un-checkpointed
/// tail. Measured on the live graph: `brain status` and `search` succeeded
/// throughout and the `.wal` GREW 12,226,075 -> 12,817,039 bytes in 20 seconds
/// while the direct route reported it corrupt.
///
/// THE VETO IS NARROW ON PURPOSE, and each narrowing is load-bearing:
///
/// * `WalUnreadable` ONLY. A truncated file, a C++ assertion or an
///   unclassified corruption is not made healthy by a writer being alive, and
///   suppressing those would trade a false alarm for a silent one.
/// * A PROVED live holder only. An absent lease file, a lease file nobody
///   holds, and a platform where we cannot ask all mean "no proof", and all
///   three keep the corruption verdict. A genuinely corrupt WAL with no live
///   writer must still be reported as corrupt — that is the counterweight, and
///   it is what stops this fix from becoming a way to never report corruption.
/// * The engine's own words survive into whatever the caller returns. The veto
///   changes the VERDICT, never the evidence.
/// * CALLER-SCOPED, in two layers. `flock` carries no holder identity, so the
///   kernel cannot tell "someone else is writing" from "I am writing" — and both
///   the daemon and every `--no-daemon` writer take the lease before they open the
///   store. [`note_self_held_write_lease`] is the exact answer: a process that
///   records its own lease is never told a stranger holds it, which is what makes
///   `brain reindex-search` (lease, then a read-only open) able to see a genuinely
///   corrupt WAL again. `db::open_failure`'s `read_write` gate is the second layer
///   and remains a STRUCTURAL approximation, not an exact one — see its docblock,
///   which now says which write-capable caller passes `read_write: false`. Anyone
///   calling this from a frame that might hold the lease owes the latch.
pub fn classify_engine_corruption_for_db(message: &str, db_path: &Path) -> Option<CorruptionKind> {
    let kind = classify_engine_corruption(message)?;
    if kind == CorruptionKind::WalUnreadable && live_writer_holds_write_lease(db_path) {
        return None;
    }
    Some(kind)
}

/// The payload of [`StoreError::FrozenCheckpointAlreadyApplied`], boxed for
/// the same reason [`EngineCorruption`] is: the rarest failure must not grow
/// every `Result` that carries a `StoreError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenCheckpointApplied {
    /// The database.
    pub path: PathBuf,
    /// Its frozen write-ahead log, `<db>.wal.checkpoint`.
    pub frozen: PathBuf,
    /// The engine's own words, verbatim.
    pub detail: String,
}

/// The payload of [`StoreError::Corruption`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineCorruption {
    pub kind: CorruptionKind,
    /// The engine's own words, VERBATIM.
    pub detail: String,
    /// The database this is about. Engine messages name no path, which is why
    /// the CLI kept a `LAST_OPENED_DB` global to guess one; a typed error can
    /// simply carry it. Filled in by the store's single open funnel, which is
    /// the frame that knows.
    pub path: Option<PathBuf>,
}

#[derive(Error, Debug)]
pub enum StoreError {
    #[error("database path {} is not a regular file or directory (FIFO, socket or device); refusing to open it", path.display())]
    SpecialDatabaseAnchor { path: std::path::PathBuf },
    #[error("database error: {0}")]
    Database(String),
    #[error("query error: {0}")]
    Query(String),
    /// nw-346. Corruption the STORAGE ENGINE reported, classified once at the
    /// FFI boundary — the only frame that provably knows an error came from the
    /// engine.
    ///
    /// The taxonomy already had two corruption variants before this one, and
    /// both describe corruption NestWeaver detected ITSELF: [`Self::CorruptValue`]
    /// (an embedded NUL in a returned string) and [`Self::EmbeddingArtifactCorrupt`]
    /// (a checksum failure). There was no variant for corruption the engine
    /// reported, which is the only kind that bears on opening a database at
    /// all. That asymmetry is nw-346 in one sentence.
    ///
    /// `detail` carries the engine's own words VERBATIM. It is the only thing
    /// that says why, and a paraphrase at this boundary is what let
    /// `daemon_held_store_error` destroy the evidence it had just classified on.
    ///
    /// BOXED deliberately. Inline, this variant is the largest in the enum and
    /// it grew `StoreError` past the point where `clippy::result_large_err`
    /// fires on `DeleteProjectCascadeError` three crates away — an error type
    /// paying, on every `Ok` return, for a payload only the rarest failure
    /// carries.
    #[error("database corruption ({}): {}", .0.kind, .0.detail)]
    Corruption(Box<EngineCorruption>),
    /// A ranking query was refused while an index publication is in flight:
    /// the ranking caches may describe a graph that no longer exists, so the
    /// query fails closed rather than answering with a successful-looking
    /// empty result (see the `ranking` module-header contract). Transient —
    /// callers should surface it as "temporarily unavailable", never as an
    /// empty graph.
    #[error("PageRank unavailable during dirty index publication")]
    RankingUnavailable,
    /// Persisted embedding metadata exists but cannot be parsed or validated.
    ///
    /// This must remain distinct from an ordinary query failure: semantic
    /// callers are allowed to tolerate model/network availability failures,
    /// but must never turn an unverified database identity into a successful
    /// lexical-only answer.
    #[error("embedding identity is unreadable: {detail}")]
    EmbeddingIdentityUnreadable { detail: String },
    #[error("not found")]
    NotFound,
    #[error("presentation limit {limit} exceeds maximum {max}")]
    PresentationLimitExceeded { limit: usize, max: usize },
    /// The computation was cancelled cooperatively before it could finish.
    /// Distinct from an empty result so callers never cache a truncated answer.
    #[error("query cancelled: {0}")]
    Cancelled(CancelReason),
    /// A returned string value failed a corruption check (an embedded NUL —
    /// never valid in any column we store). The underlying storage engine can
    /// return garbled non-primary-key strings from partial scans after
    /// delete+checkpoint cycles (LadybugDB #678); surfacing this as a distinct
    /// LOUD error is what stops a corrupted value being returned silently.
    #[error("corrupt value at column {column}: {reason}")]
    CorruptValue { column: usize, reason: String },
    /// The mapped embedding artifact failed its payload checksum, so none of
    /// its vectors can be trusted.
    ///
    /// Surfaced as a distinct LOUD error for the same reason as
    /// [`StoreError::RankingUnavailable`]: a corrupt base must degrade
    /// semantic search VISIBLY. Returning an empty result instead is
    /// indistinguishable from "this corpus has no semantic matches", and the
    /// caller then reports `semantic_applied: true` over zero contribution —
    /// exactly the silent success the deferred-verification change (nw-184)
    /// introduced.
    #[error(
        "embedding artifact payload failed its checksum; semantic search is unavailable until a re-embed"
    )]
    EmbeddingArtifactCorrupt,
    /// The database's engine format is incompatible or could not be verified
    /// without opening its recovery files.
    ///
    /// LadybugDB 0.21 changed the string hash for bytes at or above 0x80 on
    /// signed-char platforms without bumping its storage version, so the
    /// engine itself opens an older file without complaint and then silently
    /// misses primary-key lookups on non-ASCII keys. Refused BEFORE the engine
    /// opens the file (a writable 0.21 open replays and checkpoints the log),
    /// so a compatibility refusal leaves the database and recovery files intact.
    #[error(
        "database rebuild required ({code}): {path} {reason}. This NestWeaver build left the database and its recovery files untouched. To rebuild: {remedy}",
        path = .path.display(),
        code = DB_REBUILD_REQUIRED_CODE,
        remedy = DB_REBUILD_REQUIRED_REMEDY
    )]
    ///
    /// Fields are boxed so this rare variant does not grow every `Result`.
    RebuildRequired {
        path: Box<PathBuf>,
        reason: Box<str>,
    },
    /// An interrupted checkpoint left its frozen log (`<db>.wal.checkpoint`,
    /// ending in a CHECKPOINT record) after the shadow pages were already
    /// applied and `<db>.shadow` unlinked, and the engine refuses to open
    /// because it tries to re-apply them from the missing shadow. The one safe
    /// remedy is to move ONLY the frozen log aside; the active `<db>.wal` holds
    /// later commits and must stay. Not corruption, and never automated here.
    #[error(
        "database cannot open: {} is the frozen write-ahead log of a checkpoint that \
         already finished applying its pages to the database file before a crash \
         (the engine empties and deletes {}.shadow only after applying and syncing \
         it), but the engine still tries to re-apply them from that file. Move ONLY \
         the frozen log aside, then open the database again:\n  mv {} {}.applied\n\
         Do NOT move {}.wal: it holds writes committed after that checkpoint began. \
         KEEP the .applied file: after a power loss (not just a process crash) the \
         shadow's removal can reach the disk before the data file is updated, and the \
         .applied file then still holds those committed records. The storage \
         engine's own words: {detail}",
        .0.frozen.display(),
        .0.path.display(),
        .0.frozen.display(),
        .0.frozen.display(),
        .0.path.display(),
        detail = .0.detail
    )]
    FrozenCheckpointAlreadyApplied(Box<FrozenCheckpointApplied>),
    /// The graph at a publication slot is not the publication `CURRENT`
    /// names, found by the identity-checked writable open before anything was
    /// written (`GraphStore::open_expecting_identity_with_authority`).
    #[error("{0}")]
    SelectedPublicationMismatch(Box<str>),
}

impl StoreError {
    pub fn is_duplicate(&self) -> bool {
        match self {
            StoreError::Database(msg) | StoreError::Query(msg) => {
                let lower = msg.to_lowercase();
                lower.contains("already exist")
                    || lower.contains("duplicate")
                    || lower.contains("unique")
                    || lower.contains("constraint")
            }
            StoreError::Corruption(_)
            | StoreError::SpecialDatabaseAnchor { .. }
            | StoreError::EmbeddingIdentityUnreadable { .. }
            | StoreError::NotFound
            | StoreError::RankingUnavailable
            | StoreError::PresentationLimitExceeded { .. }
            | StoreError::Cancelled(_)
            | StoreError::CorruptValue { .. }
            | StoreError::EmbeddingArtifactCorrupt
            | StoreError::RebuildRequired { .. }
            | StoreError::FrozenCheckpointAlreadyApplied(_)
            | StoreError::SelectedPublicationMismatch(_) => false,
        }
    }

    /// True when this database must be rebuilt before this binary may open
    /// it. See [`StoreError::RebuildRequired`].
    pub fn is_rebuild_required(&self) -> bool {
        matches!(self, StoreError::RebuildRequired { .. })
    }

    /// The LadybugDB 0.21 checkpoint failure this error carries, if any. See
    /// [`CheckpointFailure`].
    pub fn checkpoint_failure(&self) -> Option<CheckpointFailure> {
        match self {
            StoreError::Database(msg) | StoreError::Query(msg) => classify_checkpoint_failure(msg),
            _ => None,
        }
    }

    /// True when the write this error came from COMMITTED and is durable even
    /// though the engine returned an error. A caller must not retry it (that
    /// would apply it twice); the database needs a reopen so recovery finishes
    /// the checkpoint the engine deferred.
    pub fn is_committed_despite_error(&self) -> bool {
        self.checkpoint_failure() == Some(CheckpointFailure::CommittedCheckpointDeferred)
    }

    /// True when this error represents a cancelled (incomplete) computation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, StoreError::Cancelled(_))
    }

    /// The cancellation reason, if this is a `Cancelled` error.
    pub fn cancel_reason(&self) -> Option<CancelReason> {
        match self {
            StoreError::Cancelled(reason) => Some(*reason),
            _ => None,
        }
    }

    /// Build a `StoreError` from a raw storage-engine message, classifying
    /// corruption ONCE.
    ///
    /// This is what `From<lbug::Error>` calls. It is public so the classifier
    /// can be exercised on the engine's exact phrasings — captured
    /// character-for-character from real incidents — without needing the crash
    /// that produced them.
    pub fn from_engine_message(message: impl Into<String>) -> Self {
        let detail = message.into();
        match classify_engine_corruption(&detail) {
            Some(kind) => StoreError::Corruption(Box::new(EngineCorruption {
                kind,
                detail,
                path: None,
            })),
            None => StoreError::Database(detail),
        }
    }

    /// [`Self::from_engine_message`] for the frame that knows WHICH database
    /// failed — the store's open funnel.
    ///
    /// nw-404. Two things the path-free constructor cannot do:
    ///
    /// 1. It consults [`classify_engine_corruption_for_db`], so an unreadable
    ///    WAL under a LIVE WRITER is reported as contention rather than damage.
    /// 2. It attaches the path at construction instead of leaving an outer
    ///    frame to add it, which is the nw-346 property `with_db_path` protects.
    ///
    /// The contention error is a plain [`Self::Database`] on purpose: it is the
    /// variant [`Self::is_lock_contention`] already answers for, so no consumer
    /// needs a new arm, and no new `CorruptionKind` (which would have to be a
    /// corruption, which is the claim being retracted). The engine's verbatim
    /// sentence is carried through — see [`LIVE_WRITER_DISCLOSURE`] for why
    /// carrying it is safe only with the sentinel in front of it.
    pub fn from_engine_message_for_db(message: impl Into<String>, db_path: &Path) -> Self {
        let detail = message.into();
        match classify_engine_corruption_for_db(&detail, db_path) {
            Some(kind) => StoreError::Corruption(Box::new(EngineCorruption {
                kind,
                detail,
                path: Some(db_path.to_path_buf()),
            })),
            None if classify_engine_corruption(&detail) == Some(CorruptionKind::WalUnreadable) => {
                StoreError::Database(format!(
                    "{LIVE_WRITER_DISCLOSURE} on {} and is appending to its \
                     write-ahead log right now, so the partial record at the end \
                     of the log is IN-FLIGHT WRITING, not damage — this database \
                     is not known to be corrupt and must not be recovered as if \
                     it were. Retry the read, or route it through the daemon that \
                     owns the write lock. The storage engine's own words, kept \
                     verbatim: {detail}",
                    db_path.display()
                ))
            }
            None => StoreError::Database(detail),
        }
    }

    /// Record corruption whose engine phrasing we do not recognise.
    ///
    /// For callers that know from CONTEXT that a database is damaged even
    /// though the message is unfamiliar. The point of the variant is that such
    /// a case degrades to "corruption, kind unknown" instead of falling back to
    /// [`Self::Database`], which carries no remedy at all.
    pub fn corruption_unclassified(message: impl Into<String>) -> Self {
        StoreError::Corruption(Box::new(EngineCorruption {
            kind: CorruptionKind::Unclassified,
            detail: message.into(),
            path: None,
        }))
    }

    /// True when the engine refused the open because another process holds the
    /// write lock.
    ///
    /// nw-346. Lives here for the same reason `corruption_kind` does: `repair`
    /// and the CLI read funnel both need to tell "someone holds it" from "it is
    /// damaged", and they were each deciding that from a different substring of
    /// a different message. One phrase, one place.
    ///
    /// nw-404 added a THIRD producer and no new phrase:
    /// [`LIVE_WRITER_DISCLOSURE`] contains "another process holds" verbatim, so
    /// a WAL that is merely being appended to lands in the arm this predicate
    /// already owned. That case used to fall straight through here into
    /// corruption, which is the whole defect — the distinction existed and this
    /// condition was never routed into it.
    pub fn is_lock_contention(&self) -> bool {
        match self {
            StoreError::Database(msg) | StoreError::Query(msg) => {
                let lower = msg.to_lowercase();
                lower.contains("could not set lock") || lower.contains("another process holds")
            }
            _ => false,
        }
    }

    /// The corruption kind, if this error is engine-reported corruption.
    ///
    /// Sits beside `is_duplicate` / `is_cancelled` so consumers match a variant
    /// rather than re-deriving prose one frame after it was structured.
    pub fn corruption_kind(&self) -> Option<CorruptionKind> {
        match self {
            StoreError::Corruption(corruption) => Some(corruption.kind),
            _ => None,
        }
    }

    /// The engine's verbatim words, for corruption errors.
    pub fn corruption_detail(&self) -> Option<&str> {
        match self {
            StoreError::Corruption(corruption) => Some(corruption.detail.as_str()),
            _ => None,
        }
    }

    /// The database this corruption is about, when the open funnel recorded it.
    pub fn corruption_path(&self) -> Option<&Path> {
        match self {
            StoreError::Corruption(corruption) => corruption.path.as_deref(),
            _ => None,
        }
    }

    /// Name the database a corruption error is about.
    ///
    /// Only fills an EMPTY slot: a path attached closer to the failure is
    /// better evidence than one attached by an outer frame, and a retry loop
    /// must not be able to relabel an error with a different database.
    #[must_use]
    pub fn with_db_path(self, db_path: &Path) -> Self {
        match self {
            StoreError::Corruption(mut corruption) if corruption.path.is_none() => {
                corruption.path = Some(db_path.to_path_buf());
                StoreError::Corruption(corruption)
            }
            other => other,
        }
    }
}

impl From<lbug::Error> for StoreError {
    fn from(e: lbug::Error) -> Self {
        // nw-346. Classify HERE — the single frame that provably holds an
        // engine error. Everything downstream matches a variant.
        StoreError::from_engine_message(e.to_string())
    }
}

#[cfg(test)]
mod corruption_classification_tests {

    /// V2: each transient class, including when the same chain also carries
    /// an engine sentence the corruption classifier would otherwise act on.
    #[test]
    fn transient_conditions_are_never_classified_as_corruption() {
        for (message, expected) in [
            (
                "atomic incremental vault refresh: query error: begin transaction: Query \
                 execution failed: Cannot start a new write transaction in the system. \
                 Only one write transaction at a time is allowed in the system.",
                TransientCondition::WriteTransactionCollision,
            ),
            (
                "index publication TRANSIENT: an index publication is in flight (marker \
                 age 3s) and did not finish within the 3000ms wait",
                TransientCondition::PublicationInProgress,
            ),
            (
                "refusing to overwrite a dirty publication (code link reconciliation)",
                TransientCondition::PublicationInProgress,
            ),
            (
                "health check timed out — daemon connected but unresponsive",
                TransientCondition::DaemonBusy,
            ),
            (
                "daemon did not answer backlinks within 300s; it may be wedged or saturated",
                TransientCondition::DaemonBusy,
            ),
        ] {
            assert_eq!(
                classify_transient_condition(message),
                Some(expected),
                "{message}"
            );
            assert_eq!(classify_engine_corruption(message), None, "{message}");
            let mixed = format!("{message}: The database file may be corrupted.");
            assert_eq!(
                classify_engine_corruption(&mixed),
                None,
                "a transient condition must win over a corruption phrase: {mixed}"
            );
        }
        // The counterweight: a bare engine corruption sentence is not transient.
        assert_eq!(
            classify_transient_condition("The database file may be corrupted."),
            None
        );
        assert_eq!(
            classify_engine_corruption("The database file may be corrupted."),
            Some(CorruptionKind::Unclassified)
        );
    }

    /// V2 review: a transient phrase ANYWHERE in the chain used to return
    /// "not corruption", so a timed-out health check that relayed a
    /// truncation, or a refusal to overwrite a dirty publication that wrapped
    /// an engine assertion, was never called corrupt. The transient check
    /// suppresses only the heuristic arms; the definite verdicts stand.
    #[test]
    fn a_transient_phrase_never_hides_a_definite_corruption_verdict() {
        const TRUNCATED: &str = "Cannot read checkpoint: catalog page range starts at 3567 \
                                 and spans 5 pages, outside the database file with 1696 pages";
        const ASSERTION: &str = "Assertion failed in file \"<crate>/column.cpp\" on line 289";
        for (message, expected) in [
            (
                format!("health check timed out — daemon connected but unresponsive: {TRUNCATED}"),
                CorruptionKind::FileTruncated,
            ),
            (
                format!("refusing to overwrite a dirty publication: {TRUNCATED}"),
                CorruptionKind::FileTruncated,
            ),
            (
                format!("refusing to overwrite a dirty publication: {ASSERTION}"),
                CorruptionKind::EngineAssertion,
            ),
            (
                "refusing to overwrite a dirty publication: database error: \
                 basic_string::_M_create"
                    .to_string(),
                CorruptionKind::EngineAssertion,
            ),
            (
                format!("Cannot start a new write transaction in the system: {ASSERTION}"),
                CorruptionKind::EngineAssertion,
            ),
        ] {
            assert!(
                classify_transient_condition(&message).is_some(),
                "{message}"
            );
            assert_eq!(
                classify_engine_corruption(&message),
                Some(expected),
                "{message}"
            );
        }
    }

    use super::*;

    /// nw-346. The engine's five known corruption phrasings must each classify
    /// to a KIND, at the FFI boundary, exactly once. Verbatim strings, captured
    /// from real incidents (nw-285's three reproductions and nw-332's outage) —
    /// so a phrasing change fails HERE, in one file, rather than silently
    /// unselecting a recovery path three crates away.
    #[test]
    fn every_known_engine_corruption_phrase_classifies_to_a_kind() {
        for (phrase, expected) in [
            (
                "Corrupted wal file. Read out invalid WAL record type.",
                CorruptionKind::WalUnreadable,
            ),
            // Reproduced deterministically on a temp database (garbage `.wal`,
            // no `.shadow`), captured verbatim from the engine. The first
            // phrasing does not match it and neither did the classifier until
            // the runbook was actually executed.
            (
                "Storage exception: Checksum verification failed, the WAL file is corrupted.",
                CorruptionKind::WalUnreadable,
            ),
            (
                "catalog page range starts at 3567 and spans 5 pages, outside the \
                 database file with 1696 pages",
                CorruptionKind::FileTruncated,
            ),
            (
                "Assertion failed in file \"<crate>/column.cpp\" on line 289: \
                 startOffsetInSegment + length <= state.metadata.numValues",
                CorruptionKind::EngineAssertion,
            ),
            (
                "database error: basic_string",
                CorruptionKind::EngineAssertion,
            ),
            (
                "failed to open database at /tmp/walnut/code.lbug: Runtime exception: \
                 Corrupted data: read a length of 18446744073709551615 at offset 516112, \
                 but only 217072 bytes remain.",
                CorruptionKind::Unclassified,
            ),
            (
                "Cannot replay WAL /tmp/code.lbug.wal: Error: Runtime exception: \
                 Corrupted data: read a length of 90 at offset 80, but only 32 bytes remain.",
                CorruptionKind::WalUnreadable,
            ),
            (
                "Couldn't replay shadow pages under read-only mode.",
                CorruptionKind::WalUnreplayed,
            ),
        ] {
            let error = StoreError::from_engine_message(phrase);
            assert_eq!(
                error.corruption_kind(),
                Some(expected),
                "engine phrase must classify at the FFI boundary, not at a call \
                 site: {phrase}"
            );
        }
    }

    /// The other direction, and the one that makes the first non-vacuous: an
    /// ordinary failure must NOT be called corruption.
    #[test]
    fn an_ordinary_engine_failure_is_not_corruption() {
        for benign in [
            "Could not set lock on file /tmp/x.lbug.lock",
            "Binder exception: Table Symbol does not exist.",
            "Runtime exception: Query interrupted.",
            "IO exception: Cannot open file /tmp/x.lbug.shadow: No such file or directory",
        ] {
            assert_eq!(
                StoreError::from_engine_message(benign).corruption_kind(),
                None,
                "a lock, a binder error, a cancellation and an orphaned log are \
                 not corruption: {benign}"
            );
        }
    }

    /// The drift guard, and the reason `Unclassified` exists. An engine phrase
    /// nobody has seen must still be reachable as corruption when the CONTEXT
    /// says so — it must never silently become `Database(String)` again.
    #[test]
    fn an_unrecognised_phrase_degrades_to_unclassified_not_to_generic() {
        let error = StoreError::corruption_unclassified("some future engine wording");
        assert!(matches!(
            error.corruption_kind(),
            Some(CorruptionKind::Unclassified)
        ));
        assert!(!matches!(error, StoreError::Database(_)));
    }

    /// The engine names no path, which is why the CLI kept a global to guess
    /// one. A typed error carries it — and only from the frame that knows,
    /// which is why a second attribution cannot overwrite the first.
    #[test]
    fn a_corruption_error_carries_the_database_it_is_about_and_keeps_the_first_one() {
        let error = StoreError::from_engine_message("Corrupted wal file.")
            .with_db_path(Path::new("/tmp/first.lbug"))
            .with_db_path(Path::new("/tmp/second.lbug"));
        assert_eq!(error.corruption_path(), Some(Path::new("/tmp/first.lbug")));

        // A non-corruption error is left exactly as it was.
        let benign = StoreError::from_engine_message("Could not set lock")
            .with_db_path(Path::new("/tmp/x.lbug"));
        assert!(matches!(benign, StoreError::Database(_)));
    }

    /// nw-404. The engine says the same sentence for a log that is DAMAGED and
    /// for a log that is being APPENDED TO, so a lease held by a live writer is
    /// the only thing that separates them.
    ///
    /// `flock` is per-open-file-description, so a second `open` in this very
    /// process contends with the first exactly as a second process would —
    /// which is what lets the holder be forked-free here.
    #[cfg(unix)]
    struct HeldLease {
        /// Held for the lifetime of the value; the kernel releases it on drop,
        /// which is exactly the property the probe is asking about.
        _file: std::fs::File,
    }

    #[cfg(unix)]
    impl HeldLease {
        /// Take the lease the way `acquire_db_write_lease` does: create
        /// `<db>.write.lock`, `flock(LOCK_EX | LOCK_NB)`, hold the descriptor.
        fn take(db_path: &Path) -> Self {
            use std::os::unix::io::AsRawFd;
            let mut name = db_path.to_path_buf().into_os_string();
            name.push(".write.lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(PathBuf::from(name))
                .expect("lease file");
            assert_eq!(
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0,
                "the test must actually hold the lease or it proves nothing"
            );
            HeldLease { _file: file }
        }
    }

    /// The exact sentence the live kory-brain graph produced while the daemon
    /// (pid 45771) was appending to a `.wal` that GREW 12,226,075 -> 12,817,039
    /// bytes in 20 seconds and `brain status` / `search` kept succeeding.
    const LIVE_WRITER_WAL_PHRASE: &str = "Corrupted wal file. Read out invalid WAL record type.";

    /// nw-404. A read-only open that meets a live writer must report
    /// CONTENTION, not corruption — and the runbook that tells the operator to
    /// move aside a live database's `.wal` must be unreachable from it.
    ///
    /// The third assertion is the one that actually stops the data loss:
    /// `into_diagnostic` re-runs the PURE classifier over the RENDERED error
    /// when no type survived, so an error that carries the engine's verbatim
    /// "corrupted wal" would be re-promoted to `WalUnreadable` there and print
    /// the runbook after all. Retracting the verdict is not enough; the
    /// retraction has to survive re-classification.
    #[cfg(unix)]
    #[test]
    fn a_wal_a_live_writer_is_appending_is_contention_and_can_never_reach_the_runbook() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"").unwrap();
        let _lease = HeldLease::take(&db);

        assert!(
            live_writer_holds_write_lease(&db),
            "a held flock on <db>.write.lock is the writer signal"
        );
        assert_eq!(
            classify_engine_corruption_for_db(LIVE_WRITER_WAL_PHRASE, &db),
            None,
            "a healthy database being written must not be classified as damaged"
        );

        let error = StoreError::from_engine_message_for_db(LIVE_WRITER_WAL_PHRASE, &db);
        assert_eq!(
            error.corruption_kind(),
            None,
            "no corruption kind means no `corruption_diagnostic`, which means no runbook"
        );
        assert!(
            error.is_lock_contention(),
            "it must land in the existing 'someone holds it' arm nw-346 built: {error}"
        );
        assert!(
            error.to_string().contains(LIVE_WRITER_WAL_PHRASE),
            "the engine's own words must survive the retraction: {error}"
        );
        assert_eq!(
            classify_engine_corruption(&format!("{error}")),
            None,
            "the prose fallback in `into_diagnostic` must not re-promote our own \
             disclosure back to WalUnreadable and print the move-aside runbook"
        );
    }

    /// THE COUNTERWEIGHT. The veto must be reachable ONLY by proof of a live
    /// holder, or nw-404's fix becomes a way to never report a corrupt WAL at
    /// all — which is the failure mode with the worse ending.
    ///
    /// Three "no proof" shapes, all of which must still report corruption:
    /// no lease file at all, a lease file nobody holds (it is never deleted
    /// after a release, so presence alone is evidence of nothing), and a lease
    /// that WAS held and has since been dropped.
    #[cfg(unix)]
    #[test]
    fn a_corrupt_wal_with_no_live_writer_is_still_reported_as_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"").unwrap();

        let expect_corrupt = |stage: &str| {
            assert!(
                !live_writer_holds_write_lease(&db),
                "no live writer must be claimed at stage: {stage}"
            );
            assert_eq!(
                classify_engine_corruption_for_db(LIVE_WRITER_WAL_PHRASE, &db),
                Some(CorruptionKind::WalUnreadable),
                "a genuinely unreadable log must keep its verdict at stage: {stage}"
            );
            assert_eq!(
                StoreError::from_engine_message_for_db(LIVE_WRITER_WAL_PHRASE, &db)
                    .corruption_kind(),
                Some(CorruptionKind::WalUnreadable),
                "and the operator must still get the recovery runbook at stage: {stage}"
            );
        };

        expect_corrupt("no lease file has ever existed");

        // A lease file with nobody holding it. `acquire_db_write_lease` never
        // deletes it, so every database a writer has EVER touched has one.
        let mut name = db.clone().into_os_string();
        name.push(".write.lock");
        std::fs::write(PathBuf::from(name), b"").unwrap();
        expect_corrupt("the lease file exists but is unheld");

        let lease = HeldLease::take(&db);
        assert!(live_writer_holds_write_lease(&db));
        drop(lease);
        expect_corrupt("the lease was held and has been released");
    }

    /// The other half of "keep it narrow": a live writer does not make a
    /// TRUNCATED file, a C++ assertion or an unclassified corruption healthy.
    /// Only the WAL-tail reading is ambiguous under an active append, so only
    /// that verdict may be retracted.
    #[cfg(unix)]
    #[test]
    fn a_live_writer_does_not_excuse_any_corruption_but_the_wal_tail() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"").unwrap();
        let _lease = HeldLease::take(&db);

        for (phrase, expected) in [
            (
                "catalog page range starts at 3567 and spans 5 pages, outside the \
                 database file with 1696 pages",
                CorruptionKind::FileTruncated,
            ),
            (
                "Assertion failed in file \"<crate>/column.cpp\" on line 289: x <= y",
                CorruptionKind::EngineAssertion,
            ),
            (
                "database error: basic_string",
                CorruptionKind::EngineAssertion,
            ),
        ] {
            assert_eq!(
                classify_engine_corruption_for_db(phrase, &db),
                Some(expected),
                "a live writer must not suppress this verdict: {phrase}"
            );
        }

        // And an ordinary failure is still not corruption, lease or no lease.
        assert_eq!(
            classify_engine_corruption_for_db(
                "Binder exception: Table Symbol does not exist.",
                &db
            ),
            None
        );
    }

    /// nw-404, review defect 1: THE SELF-LEASE CASE, which had no test.
    ///
    /// `flock` conflicts between open file DESCRIPTIONS, so the probe opens a
    /// second descriptor and gets `EWOULDBLOCK` from a lease this very process
    /// holds. `nestweaver brain reindex-search` is exactly that shape — take the
    /// write lease, then do a read-only `open_store` — so against a GENUINELY
    /// damaged WAL it suppressed `db_wal_corrupt` and told the operator to wait
    /// for "another process", which is verbatim the failure the `db_wal_corrupt`
    /// docblock in `src/main.rs` records against `repair`: "naming a process
    /// that does not exist".
    ///
    /// The counterweight rides in the same test on purpose: the latch must
    /// retract the claim for THIS lease and for no other. A second database with
    /// its own held lease keeps its contention answer throughout, and dropping
    /// the latch restores the veto for the first — so a latch that leaked (by
    /// database, or by outliving its lease) fails here rather than in the field,
    /// where it would mean corruption reported as contention forever.
    #[cfg(unix)]
    #[test]
    fn a_write_lease_this_process_holds_itself_cannot_suppress_a_corrupt_wal() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("mine.lbug");
        let theirs = dir.path().join("theirs.lbug");
        std::fs::write(&mine, b"").unwrap();
        std::fs::write(&theirs, b"").unwrap();
        let _my_lease = HeldLease::take(&mine);
        let _their_lease = HeldLease::take(&theirs);

        // The kernel's answer, which is the defect: a lock held by this process
        // is indistinguishable from a stranger's.
        assert!(
            live_writer_holds_write_lease(&mine),
            "the raw flock probe cannot see whose descriptor holds the lease — \
             if this stops being true the latch below is testing nothing"
        );

        let latch = note_self_held_write_lease(&mine);
        assert!(
            self_holds_write_lease(&mine),
            "the latch must be readable through the same path spelling it was \
             armed with, or it silently does nothing"
        );
        assert!(
            !live_writer_holds_write_lease(&mine),
            "a lease this process holds is not ANOTHER process writing"
        );
        assert_eq!(
            classify_engine_corruption_for_db(LIVE_WRITER_WAL_PHRASE, &mine),
            Some(CorruptionKind::WalUnreadable),
            "the holder must see a damaged log as damaged; suppressing it here \
             is the false negative that leaves a corrupt database unreported"
        );
        assert_eq!(
            StoreError::from_engine_message_for_db(LIVE_WRITER_WAL_PHRASE, &mine).corruption_kind(),
            Some(CorruptionKind::WalUnreadable),
            "and the recovery runbook must be reachable, which is the whole \
             point of reporting it"
        );

        // COUNTERWEIGHT 1: a latch on one database says nothing about another.
        assert!(
            !self_holds_write_lease(&theirs),
            "the latch is keyed by lease file, not by a process-wide flag"
        );
        assert!(live_writer_holds_write_lease(&theirs));
        assert_eq!(
            classify_engine_corruption_for_db(LIVE_WRITER_WAL_PHRASE, &theirs),
            None,
            "a lease held by someone else must still retract the WAL verdict — \
             that is nw-404's original fix and it must survive this one"
        );

        // COUNTERWEIGHT 2: the latch cannot outlive the lease. A stale `true`
        // would suppress every corruption report for this database forever.
        drop(latch);
        assert!(!self_holds_write_lease(&mine));
        assert!(live_writer_holds_write_lease(&mine));
        assert_eq!(
            classify_engine_corruption_for_db(LIVE_WRITER_WAL_PHRASE, &mine),
            None
        );
    }

    /// nw-404, review defect 2: the sentinel is SCOPED to the verdict it can
    /// speak to.
    ///
    /// The phrase [`LIVE_WRITER_DISCLOSURE`] has three producers and only one of
    /// them proved a live writer against a WAL. As a whole-function short
    /// circuit, either of the other two — the daemon's boot refusal and
    /// `require_exclusive_store_access`'s "another process holds the write
    /// lease" — suppressed EVERY corruption kind wherever their prose appeared
    /// in an error chain, which is a silent failure traded for a loud one.
    #[test]
    fn the_live_writer_sentinel_cannot_suppress_a_verdict_it_never_spoke_to() {
        // The daemon's boot refusal, verbatim from `server.rs`. Note the db
        // path: a directory called `walnut` puts "wal" in the message and the
        // sentence already says "corruption", so this lands in the
        // unreadable-WAL arm on prose alone. It must still be retracted — this
        // message is about a lease, not a log. The restore-in-progress clause
        // added after this sentence neither removes "corruption" nor adds a
        // word this classifier keys on (`restore`/`backup` are not part of
        // its vocabulary), so the bait is unchanged and this fixture still
        // proves the same thing.
        const DAEMON_REFUSAL: &str = "another process holds the write lease for \
             /home/u/walnut/brain.lbug. Stop it before starting a daemon — two writers \
             against this store risk corruption — unless a `nestweaver backup restore` \
             is in progress against this database, in which case wait for it to finish.";
        assert_eq!(
            classify_engine_corruption(DAEMON_REFUSAL),
            None,
            "a contention message must never print the move-aside-your-WAL runbook"
        );

        // ...and the corruption kinds a lease says NOTHING about must survive
        // the same prose. `into_diagnostic` re-classifies rendered error CHAINS,
        // so a contention sentence and an engine sentence share one string
        // routinely.
        for (engine_phrase, expected) in [
            (
                "catalog page range starts at 3567 and spans 5 pages, outside the \
                 database file with 1696 pages",
                CorruptionKind::FileTruncated,
            ),
            (
                "Assertion failed in file \"<crate>/column.cpp\" on line 289: x <= y",
                CorruptionKind::EngineAssertion,
            ),
            (
                "database error: basic_string",
                CorruptionKind::EngineAssertion,
            ),
        ] {
            let phrase = format!("{DAEMON_REFUSAL} {engine_phrase}");
            assert_eq!(
                classify_engine_corruption(&phrase),
                Some(expected),
                "a lease-contention sentence has no bearing on this verdict and \
                 must not suppress it: {phrase}"
            );
        }

        // And the producer that DID prove a live writer keeps its retraction —
        // this is the sentinel's actual job and it is unchanged.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"").unwrap();
        let disclosure = format!(
            "{LIVE_WRITER_DISCLOSURE} on {} ... The storage engine's own words, \
             kept verbatim: {LIVE_WRITER_WAL_PHRASE}",
            db.display()
        );
        assert_eq!(
            classify_engine_corruption(&disclosure),
            None,
            "the prose fallback must not re-promote our own disclosure"
        );
    }

    /// The engine's own words must survive classification verbatim. The nw-332
    /// regression was a call site that classified correctly and then paraphrased
    /// the evidence away, so the NEXT classifier downstream saw only the
    /// paraphrase and reached a different — contradictory — conclusion.
    #[test]
    fn classification_never_replaces_the_engines_own_words() {
        const ENGINE: &str = "Corrupted wal file. Read out invalid WAL record type.";
        let error = StoreError::from_engine_message(ENGINE);
        assert_eq!(error.corruption_detail(), Some(ENGINE));
        assert!(
            error.to_string().contains(ENGINE),
            "the rendered error must still carry the engine's sentence: {error}"
        );
    }

    /// nw-285. The registry path and the username in it must not survive a
    /// user-facing render. Linux CI (`/home/runner/...`) and a developer
    /// laptop (`/Users/<name>/...`) share the `/.cargo/registry/` marker.
    #[test]
    fn redact_build_paths_strips_home_and_registry_prefix() {
        let raw = "query error: Assertion failed in file \
                   \"/home/runner/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/\
lbug-0.21.2/lbug-src/src/include/common/concurrent_vector.h\" on line 76: \
                   index != nullptr";
        let redacted = super::redact_build_paths(raw);
        assert!(
            !redacted.contains(".cargo/registry"),
            "the registry path survived: {redacted}"
        );
        assert!(
            !redacted.contains("/home/runner"),
            "the runner home survived: {redacted}"
        );
        assert!(
            redacted.contains("<dep>/lbug-0.21.2/"),
            "the crate-relative remainder must survive: {redacted}"
        );
        assert!(
            redacted.contains("index != nullptr"),
            "the assertion text is the diagnostic part: {redacted}"
        );
    }
}
