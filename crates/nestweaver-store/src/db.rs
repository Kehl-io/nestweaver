use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::error::StoreError;
use crate::native_admission::{Admission, ConnectionRegistration, Mode, NativeAdmission};
use crate::ranking::QueryIntent;
use crate::write_lease::{DbWriteLease, WriteLeaseError, acquire_db_write_lease};

thread_local! {
    /// Applies only inside a synchronous read operation. Never propagated to
    /// unrelated requests or pooled threads after the scope returns/unwinds.
    static READ_DEADLINE: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

struct ReadDeadlineRestore(Option<std::time::Instant>);
impl Drop for ReadDeadlineRestore {
    fn drop(&mut self) {
        READ_DEADLINE.set(self.0);
    }
}

/// Dead fraction at which the embedding base is worth rewriting. 20% matches
/// the threshold shape used by segment-merge reclaim in Lucene and by Milvus's
/// automatic compaction.
const EMBEDDING_COMPACT_TOMBSTONE_RATIO: f64 = 0.20;

/// Absolute floor for ratio-triggered compaction. Below this the ratio is noisy
/// and the reclaim is not worth a rewrite.
const EMBEDDING_COMPACT_MIN_TOMBSTONES: usize = 1_000;

/// Occupancy of the embedding sidecar: what a query can match, what is
/// tombstoned but still on disk, and what the base physically stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingIndexOccupancy {
    /// Vectors a query can actually match.
    pub live: usize,
    /// Base rows hidden by tombstones — reclaimable by compaction.
    pub tombstoned: usize,
    /// `live + tombstoned`: what the artifact physically holds.
    pub stored: usize,
}

impl EmbeddingIndexOccupancy {
    /// Fraction of stored vectors that are dead, in `0.0..=1.0`. Zero for an
    /// empty index — an index with nothing in it is not "100% dead", and
    /// reporting it that way would trip every ratio threshold on a fresh brain.
    pub fn tombstone_ratio(&self) -> f64 {
        if self.stored == 0 {
            return 0.0;
        }
        self.tombstoned as f64 / self.stored as f64
    }
}

/// Typed results for the two durable embedding reconciliation sub-stages.
/// Legacy retirement is not attempted until canonical persistence succeeds.
#[derive(Debug)]
pub struct EmbeddingIndexReconciliation {
    pub removed: usize,
    pub canonical_persistence: Result<(), StoreError>,
    pub legacy_retirement: Option<Result<bool, StoreError>>,
}

/// Cached PPR adjacency graph keyed on `(graph_generation, scope_hash, intent)`.
///
/// Stores the output of `load_ppr_graph` so repeated PPR calls within the same
/// graph generation reuse the pre-built adjacency structures instead of firing
/// multiple DB queries on every invocation.
pub(crate) struct PprGraphCached {
    /// The `graph_generation` value at cache-fill time. Compared on every
    /// lookup; a mismatch means the graph changed and the cache is stale.
    pub generation: u64,
    /// `DefaultHasher` hash of the concatenated node_query + edge_query strings
    /// from the `GraphScope`. Encodes the scope identity cheaply.
    pub scope_hash: u64,
    /// The `QueryIntent` (or `None`) that was in effect when the graph was built.
    /// Edge weights are intent-dependent, so different intents need separate entries.
    pub intent: Option<QueryIntent>,
    /// Ordered list of all node UIDs in scope.
    pub uids: Vec<String>,
    /// Adjacency in the exact shape `forward_push_ppr` borrows, so a reader can
    /// hand it straight to the algorithm instead of rebuilding one per call.
    pub adjacency: nestweaver_algorithms::graph::AdjacencyData,
}

#[derive(Default)]
struct IndexPublicationLeaseState {
    owner: Option<u64>,
    owner_label: Option<String>,
    owner_since: Option<std::time::Instant>,
    revision: u64,
    /// Token that explicitly reserved or recovered this publication. An
    /// inherited generation base alone cannot authorize a new snapshot lease.
    reservation_owner: Option<u64>,
    next_token: u64,
    waiters: usize,
}

#[derive(Default)]
struct IndexPublicationLeaseCoordinator {
    state: Mutex<IndexPublicationLeaseState>,
    available: Condvar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexPublicationReservationState {
    Unreserved,
    Fresh,
    Recovered,
}

#[derive(Debug)]
struct IndexPublicationGenerationReservation {
    generation: u64,
    recovered: bool,
}

/// Exclusive, Send-safe ownership of one graph publication lifetime.
///
/// The lease holds no mutex guard. A publisher owns it from before marker
/// establishment through every graph mutation and durable finalization. If it
/// is dropped early, only live-process exclusivity is released: the dirty
/// marker and reserved generation remain fail-closed for the next owner to
/// recover.
#[must_use = "hold the publication lease through graph mutation and durable finalization"]
pub struct IndexPublicationLease<'a> {
    store: &'a GraphStore,
    token: u64,
    reservation: Cell<IndexPublicationReservationState>,
    released: bool,
}

impl std::fmt::Debug for IndexPublicationLease<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IndexPublicationLease")
            .field("token", &self.token)
            .field("reservation", &self.reservation.get())
            .field("released", &self.released)
            .finish_non_exhaustive()
    }
}

impl IndexPublicationLease<'_> {
    /// Diagnostic operation label, independent of publication authority.
    pub fn set_operation(&self, operation: &str) {
        let mut state = self
            .store
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.owner == Some(self.token) {
            state.owner_label = Some(operation.to_string());
        }
    }

    /// The store whose publication lifetime this lease exclusively owns.
    pub fn store(&self) -> &GraphStore {
        self.store
    }

    /// Verify that dirty N+1 and clean N+2 remain available.
    pub fn preflight_generation(&self) -> Result<(), StoreError> {
        self.store
            .preflight_index_publication_generation(self.token)
    }

    /// Verify that an in-memory publication has one successor available.
    pub fn preflight_transient_generation(&self) -> Result<(), StoreError> {
        self.store
            .preflight_transient_index_publication_generation(self.token)
    }

    /// Reserve or recover the dirty N+1 generation for this owner.
    pub fn reserve_generation(&self) -> Result<u64, StoreError> {
        let prior = self.reservation.get();
        let reserved = self
            .store
            .reserve_index_publication_generation(self.token)?;
        self.store
            .record_index_publication_reservation_owner(self.token)?;
        if prior == IndexPublicationReservationState::Unreserved {
            self.reservation.set(if reserved.recovered {
                IndexPublicationReservationState::Recovered
            } else {
                IndexPublicationReservationState::Fresh
            });
        }
        Ok(reserved.generation)
    }

    /// Re-derive an inherited publication base whose N+1/N+2 successors are
    /// unavailable. See
    /// [`GraphStore::rederive_unavailable_index_publication_base`].
    pub fn rederive_unavailable_generation_base(
        &self,
        generation_path: &std::path::Path,
    ) -> Result<Option<u64>, StoreError> {
        self.store
            .rederive_unavailable_index_publication_base(self.token, generation_path)
    }

    /// Whether this owner inherited an already-dirty publication.
    pub fn is_recovered(&self) -> bool {
        self.reservation.get() == IndexPublicationReservationState::Recovered
    }

    /// Refuse snapshot reads unless this owner acquired a fully clean store.
    pub fn ensure_clean_for_snapshot(&self) -> Result<(), StoreError> {
        self.store
            .ensure_clean_index_publication_for_snapshot(self.token)
    }

    /// Return the clean N+2 generation prepared by this owner.
    pub fn clean_generation(&self) -> Result<u64, StoreError> {
        self.store.clean_index_publication_generation(self.token)
    }

    /// Make this owner's prepared clean generation live.
    pub fn publish_clean_generation(&self) -> Result<u64, StoreError> {
        self.store
            .publish_clean_index_publication_generation(self.token)
    }

    /// Preserve fail-closed monotonicity after marker retirement failed.
    pub fn fail_clean_generation(&self) -> Result<(), StoreError> {
        self.store
            .fail_clean_index_publication_generation(self.token)
    }

    /// Retire this owner's in-memory dirty generation reservation.
    pub fn complete_generation(&self) -> Result<(), StoreError> {
        self.store.complete_index_publication_generation(self.token)
    }

    /// Compute PageRank over `scope` while this owner's publication is still
    /// dirty, so the fresh sidecar can land BEFORE the marker retires. The
    /// fail-closed guards on [`GraphStore::compute_pagerank`] stop outsiders
    /// from ranking mid-publication state; the publication owner ranks the
    /// graph it just committed, which is exactly the state the marker's
    /// retirement then vouches for. Token-validated like every other lease
    /// method.
    pub fn compute_pagerank(
        &self,
        damping: f64,
        iterations: u32,
        scope: &crate::ranking::GraphScope,
    ) -> Result<(), StoreError> {
        self.store.validate_index_publication_owner(self.token)?;
        self.store
            .compute_pagerank_for_publication_owner(damping, iterations, scope)
    }

    /// Persist the freshly computed PageRank sidecar during this owner's dirty
    /// publication window. Same exemption as [`Self::compute_pagerank`]: the
    /// guarded [`GraphStore::save_pagerank_cache`] refuses to persist
    /// mid-publication state for outsiders, but the owner must persist before
    /// the marker retires or a crash in between leaves a clean-reporting
    /// publication with no ranks.
    pub fn save_pagerank(&self, path: &Path) -> Result<(), StoreError> {
        self.store.validate_index_publication_owner(self.token)?;
        let clean_generation = self.clean_generation()?;
        self.store
            .save_pagerank_cache_for_publication_owner(path, clean_generation)
    }

    /// Restore the prior canonical generation when no graph mutation occurred.
    pub fn cancel_generation(&self) -> Result<(), StoreError> {
        if self.reservation.get() != IndexPublicationReservationState::Fresh {
            return Err(StoreError::Query(
                "only a fresh index publication owner may cancel its generation".into(),
            ));
        }
        self.store.cancel_index_publication_generation(self.token)
    }

    /// Release live-process ownership after explicit successful publication.
    pub fn release(mut self) -> Result<(), StoreError> {
        self.store.release_index_publication_lease(self.token)?;
        self.released = true;
        Ok(())
    }
}

impl Drop for IndexPublicationLease<'_> {
    fn drop(&mut self) {
        if !self.released
            && let Err(error) = self.store.release_index_publication_lease(self.token)
        {
            tracing::error!(%error, "failed to release index publication lease");
        }
    }
}

/// The engine handle behind a [`GraphStore`], replaceable in place.
///
/// LadybugDB 0.21 can finish a write and then refuse every later checkpoint
/// until the database is reopened (see
/// [`crate::error::CheckpointFailure::CommittedCheckpointDeferred`]). The
/// daemon shares one `Arc<GraphStore>` everywhere, so the reopen happens
/// here, behind the one door every connection goes through
/// ([`GraphStore::conn`]): each [`StoreConnection`] holds a read guard for its
/// whole life, and [`GraphStore::reopen_after_deferred_checkpoint`] swaps the
/// handle only when it can take the write guard WITHOUT waiting. It never
/// blocks, so a thread that already holds a connection and opens a second one
/// can never deadlock behind a pending reopen.
pub(crate) struct ReopenableDatabase {
    native_admission: NativeAdmission,
    gate: std::sync::RwLock<()>,
    cell: std::cell::UnsafeCell<Option<lbug::Database>>,
    /// Set while an escalated reopen waits for open connections to finish:
    /// new connections wait for it to clear (see `wait_out_hold_off`).
    holding_off: std::sync::atomic::AtomicBool,
    /// Why the last reopen attempt failed, while the handle stays closed and
    /// the reopen keeps being retried.
    last_reopen_error: std::sync::Mutex<Option<String>>,
}

// SAFETY: `cell` is only written under the exclusive `gate` guard (in
// `GraphStore::reopen_after_deferred_checkpoint`), and only read through a
// shared `gate` guard that outlives every reference handed out
// (`StoreConnection` owns the guard). `lbug::Database` itself is Send + Sync.
unsafe impl Sync for ReopenableDatabase {}
unsafe impl Send for ReopenableDatabase {}

impl ReopenableDatabase {
    fn new(db: lbug::Database) -> Self {
        Self {
            native_admission: NativeAdmission::default(),
            gate: std::sync::RwLock::new(()),
            cell: std::cell::UnsafeCell::new(Some(db)),
            holding_off: std::sync::atomic::AtomicBool::new(false),
            last_reopen_error: std::sync::Mutex::new(None),
        }
    }

    /// Hold off new connections until the returned guard drops. Always
    /// released, including on an early return or a panic.
    fn hold_off_new_connections(&self) -> HoldOff<'_> {
        self.holding_off
            .store(true, std::sync::atomic::Ordering::SeqCst);
        HoldOff(&self.holding_off)
    }

    /// Wait while an escalated reopen holds off new connections. The hold-off
    /// is bounded by the reopen's own deadline, so this wait is too.
    ///
    /// Never parks an async executor thread: on a multi-threaded tokio worker
    /// the wait runs inside `block_in_place` (the worker's other tasks move to
    /// another thread; on a blocking-pool thread it is a plain call), and on a
    /// current-thread runtime, whose one thread IS the executor, it does not
    /// wait at all. That reader then simply takes its connection and the
    /// reopen waits for it, within its own bounded window.
    fn wait_out_hold_off(&self) {
        if !self.holding_off.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let wait = || {
            while self.holding_off.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
            Err(_) => wait(),
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(wait),
            Ok(_) => {}
        }
    }
}

struct HoldOff<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for HoldOff<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A connection to a [`GraphStore`], holding the engine handle open for its
/// whole lifetime.
///
/// Deliberately NOT a `Deref` to [`lbug::Connection`]. The engine's own types
/// are tied to the DATABASE's lifetime, not the connection's: `query` returns
/// `QueryResult<'db>` and `PreparedStatement` has no lifetime at all, so either
/// could outlive the read guard that keeps the handle from being swapped by a
/// reopen, and then point into a closed database. Every result and statement
/// handed out here borrows THIS connection ([`StoreRows`], [`StoreStatement`]),
/// so the compiler refuses any use after the guard is gone.
///
/// It also owns one engine behaviour every writer needs: LadybugDB 0.21 can
/// fail a statement AFTER its transaction committed ("Transaction committed
/// successfully, but the post-commit checkpoint failed"). That is reported as
/// success with no rows, and the store is flagged for a reopen (see
/// [`GraphStore::reopen_required`]). Reporting it as a failure would invite a
/// retry that applies the write twice.
///
/// The one exception is a bulk `COPY … FROM`. The engine writes copied rows
/// straight into data pages and logs no row records for them; the checkpoint
/// it forces after the COPY is what makes them durable (`replayCopyTableRecord`
/// in `src/storage/wal/records/copy_table_record_replay.cpp` is a no-op). If
/// that checkpoint fails, the rows are visible on this handle but the reopen
/// loses them, so a transaction that ran a COPY reports the failure as a
/// failure (see [`bulk_copy_not_durable`]).
pub struct StoreConnection<'a> {
    // Declared first so it drops BEFORE the guard below.
    conn: std::mem::ManuallyDrop<lbug::Connection<'a>>,
    configured_timeout_ms: std::sync::atomic::AtomicU64,
    native_call: std::sync::Mutex<()>,
    #[cfg(test)]
    native_timeout_ms: std::sync::atomic::AtomicU64,
    _native_registration: Option<ConnectionRegistration<'a>>,
    deferred: Option<&'a PendingReopen>,
    /// An explicit `BEGIN TRANSACTION` is open on this connection.
    explicit_transaction: std::sync::atomic::AtomicBool,
    /// The open transaction (explicit, or the statement now running) ran a
    /// bulk `COPY … FROM`, whose rows only a checkpoint makes durable.
    bulk_copy_pending: std::sync::atomic::AtomicBool,
    native_admission: Option<&'a NativeAdmission>,
    // Keep the native database open through destruction and unregistering.
    _open: Option<std::sync::RwLockReadGuard<'a, ()>>,
}

// Restore the caller's connection timer before releasing native admission.
struct NativeCallAdmission<'c, 'a> {
    _timeout: Option<NativeTimeoutRestore<'c, 'a>>,
    _admission: Option<Admission<'c>>,
    _connection_call: std::sync::MutexGuard<'c, ()>,
}

struct NativeTimeoutRestore<'c, 'a> {
    connection: &'c StoreConnection<'a>,
}

impl Drop for NativeTimeoutRestore<'_, '_> {
    fn drop(&mut self) {
        self.connection.set_native_query_timeout(
            self.connection
                .configured_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        );
    }
}

impl Drop for StoreConnection<'_> {
    fn drop(&mut self) {
        let admission = self
            .native_admission
            .map(|gate| gate.acquire_exclusive_cleanup());
        // Observation must not prevent destruction even if a test hook panics.
        #[cfg(test)]
        let observed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(gate) = self.native_admission {
                gate.observe(Mode::Exclusive, "drop");
            }
        }));
        // SAFETY: conn is initialized once, never moved out, and destroyed only
        // here. The reopen guard is still alive; rollback owns admission.
        unsafe {
            std::mem::ManuallyDrop::drop(&mut self.conn);
        }
        drop(self._native_registration.take());
        drop(admission);
        #[cfg(test)]
        if let Err(payload) = observed {
            std::panic::resume_unwind(payload);
        }
    }
}

/// Rows of one statement, borrowing the [`StoreConnection`] that ran it.
pub struct StoreRows<'c, 'a> {
    inner: Option<lbug::QueryResult<'a>>,
    _connection: std::marker::PhantomData<&'c StoreConnection<'a>>,
}

impl Iterator for StoreRows<'_, '_> {
    type Item = Vec<lbug::Value>;
    fn next(&mut self) -> Option<Self::Item> {
        self.inner
            .as_mut()?
            .next()
            .map(|row| row.expect("LadybugDB row value conversion failed"))
    }
}

impl std::fmt::Debug for StoreRows<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(rows) => write!(f, "StoreRows({rows})"),
            None => f.write_str("StoreRows(committed, no rows)"),
        }
    }
}

impl std::fmt::Display for StoreRows<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(rows) => write!(f, "{rows}"),
            None => Ok(()),
        }
    }
}

/// What a statement does to the connection's transaction, as far as the
/// durability of a bulk COPY is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatementEffect {
    Begin,
    End,
    BulkCopy,
    Other,
}

/// Classify `query` by its words. A false positive only makes a checkpoint
/// failure read as a failure, which is the safe direction.
fn statement_effect(query: &str) -> StatementEffect {
    let mut words = query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty());
    match words.next() {
        Some(word) if word.eq_ignore_ascii_case("BEGIN") => StatementEffect::Begin,
        Some(word)
            if word.eq_ignore_ascii_case("COMMIT") || word.eq_ignore_ascii_case("ROLLBACK") =>
        {
            StatementEffect::End
        }
        Some(word)
            if word.eq_ignore_ascii_case("COPY")
                && words.any(|word| word.eq_ignore_ascii_case("FROM")) =>
        {
            StatementEffect::BulkCopy
        }
        _ => StatementEffect::Other,
    }
}

/// The error for a transaction that ran a bulk COPY and whose checkpoint the
/// engine then deferred: the rows it loaded are NOT durable.
///
/// The engine's own wording ("Transaction committed successfully … The
/// committed data is durable and will be recovered on restart") is true of
/// rows the log holds and false of copied rows, which it never logs. Only the
/// underlying cause is kept, with the frozen-log sentence reworded, so the
/// message never classifies as
/// [`crate::error::CheckpointFailure::CommittedCheckpointDeferred`] and no
/// caller can read it as committed.
fn bulk_copy_not_durable(message: &str) -> String {
    const RETRY_CHECKPOINT: &str = "statement again:";
    const FROZEN: &str = "the frozen wal of an earlier checkpoint is still pending";
    let lower = message.to_ascii_lowercase();
    let mut cause = match lower.find(RETRY_CHECKPOINT) {
        Some(at) => message[at + RETRY_CHECKPOINT.len()..].trim().to_string(),
        None => message.to_string(),
    };
    while let Some(at) = cause.to_ascii_lowercase().find(FROZEN) {
        cause.replace_range(
            at..at + FROZEN.len(),
            "the log of an earlier interrupted checkpoint is still on disk",
        );
    }
    format!(
        "bulk COPY was NOT made durable: the storage engine loads COPY rows into data \
         pages that only its post-COPY checkpoint persists, and that checkpoint failed, so \
         the rows can be lost when the store reopens (the daemon reopens it automatically). \
         Nothing this transaction loaded by COPY may be treated as written. Cause: {cause}"
    )
}

fn statement_begins_write_transaction(query: &str) -> bool {
    let mut words = query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty());
    words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("BEGIN"))
        && !words.any(|word| word.eq_ignore_ascii_case("READ"))
}

fn statement_controls_transaction(query: &str) -> bool {
    query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| {
            ["BEGIN", "COMMIT", "ROLLBACK", "CHECKPOINT"]
                .iter()
                .any(|control| word.eq_ignore_ascii_case(control))
        })
}

// The pinned native Cypher grammar includes separators that Rust's
// char::is_whitespace omits (FS–US and U+180E).
fn native_cypher_whitespace(value: char) -> bool {
    matches!(value, ' ' | '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r'
        | '\u{001C}'..='\u{001F}' | '\u{1680}' | '\u{180E}'
        | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}'
        | '\u{205F}' | '\u{3000}' | '\u{00A0}' | '\u{202F}')
}

// Detect only statement-leading CHECKPOINT, preserving quoted data,
// backtick identifiers and the native grammar's nonnested block comments.
fn statement_has_checkpoint(query: &str) -> bool {
    let bytes = query.as_bytes();
    let mut index = 0;
    let mut leading = true;
    while index < bytes.len() {
        let character = query[index..]
            .chars()
            .next()
            .expect("index is a character boundary");
        if native_cypher_whitespace(character) {
            index += character.len_utf8();
            continue;
        }
        match bytes[index] {
            b';' => {
                leading = true;
                index += 1;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' && bytes[index] != b'\r' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index < bytes.len() {
                    if bytes.get(index..index + 2) == Some(&b"*/"[..]) {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            }
            quote @ (b'\'' | b'"' | b'`') => {
                leading = false;
                index += 1;
                while index < bytes.len() {
                    if quote != b'`' && bytes[index] == b'\\' {
                        index = (index + 2).min(bytes.len());
                    } else if bytes[index] == quote {
                        index += 1;
                        // Native EscapedSymbolicName permits adjacent backtick
                        // segments; ordinary string quotes do not escape by doubling.
                        if quote == b'`' && bytes.get(index) == Some(&quote) {
                            index += 1;
                        } else {
                            break;
                        }
                    } else {
                        index += 1;
                    }
                }
            }
            value if value.is_ascii_alphabetic() || value == b'_' => {
                let start = index;
                index += 1;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                if leading && query[start..index].eq_ignore_ascii_case("CHECKPOINT") {
                    return true;
                }
                leading = false;
            }
            _ => {
                leading = false;
                index += character.len_utf8();
            }
        }
    }
    false
}

/// A prepared statement, borrowing the [`StoreConnection`] that prepared it.
pub struct StoreStatement<'c> {
    inner: lbug::PreparedStatement,
    effect: StatementEffect,
    exclusive: bool,
    checkpoint: bool,
    _connection: std::marker::PhantomData<&'c ()>,
}

impl StoreStatement<'_> {
    /// True if the statement only reads.
    pub fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
}

impl<'a> StoreConnection<'a> {
    /// Wrap a connection to a database this code opened itself (a probe, a
    /// migration). Such a handle is never swapped, so no guard is needed.
    pub(crate) fn unguarded(conn: lbug::Connection<'a>) -> Self {
        Self {
            conn: std::mem::ManuallyDrop::new(conn),
            configured_timeout_ms: std::sync::atomic::AtomicU64::new(0),
            native_call: std::sync::Mutex::new(()),
            #[cfg(test)]
            native_timeout_ms: std::sync::atomic::AtomicU64::new(0),
            _native_registration: None,
            _open: None,
            deferred: None,
            explicit_transaction: std::sync::atomic::AtomicBool::new(false),
            bulk_copy_pending: std::sync::atomic::AtomicBool::new(false),
            native_admission: None,
        }
    }

    /// Run one statement.
    pub fn query(&self, query: &str) -> Result<StoreRows<'_, 'a>, lbug::Error> {
        // Raw queries may contain multiple statements. Preserve that native
        // behavior and conservatively exclude them for the entire call.
        let _admission = self.admit_native(
            Mode::Exclusive,
            true,
            statement_has_checkpoint(query),
            "query",
        )?;
        if let Some(gate) = self.native_admission
            && statement_begins_write_transaction(query)
        {
            gate.observe_write("BEGIN TRANSACTION");
        }
        let effect = statement_effect(query);
        self.note_statement_start(effect);
        let result = self.conn.query(query);
        let settled = self.settle(result);
        self.note_statement_end(effect);
        settled
    }

    /// Prepare one statement.
    pub fn prepare(&self, query: &str) -> Result<StoreStatement<'_>, lbug::Error> {
        // Preparing a write can itself commit a newly opened transaction;
        // is_read_only is available only after preparation returns.
        let _admission = self.admit_native(Mode::Exclusive, true, false, "prepare")?;
        let inner = self.conn.prepare(query)?;
        let exclusive = !inner.is_read_only() || statement_controls_transaction(query);
        Ok(StoreStatement {
            inner,
            effect: statement_effect(query),
            exclusive,
            checkpoint: statement_has_checkpoint(query),
            _connection: std::marker::PhantomData,
        })
    }

    /// Execute a prepared statement.
    pub fn execute(
        &self,
        statement: &mut StoreStatement<'_>,
        params: Vec<(&str, lbug::Value)>,
    ) -> Result<StoreRows<'_, 'a>, lbug::Error> {
        let mode = if statement.exclusive {
            Mode::Exclusive
        } else {
            Mode::Read
        };
        let _admission =
            self.admit_native(mode, !statement.exclusive, statement.checkpoint, "execute")?;
        // `exclusive` is `!is_read_only()` (or transaction control), already
        // computed at prepare: no extra native call on the hot path.
        if let Some(gate) = self.native_admission
            && statement.exclusive
        {
            gate.observe_write("write statement");
        }
        self.note_statement_start(statement.effect);
        let result = self.conn.execute(&mut statement.inner, params);
        let settled = self.settle(result);
        self.note_statement_end(statement.effect);
        settled
    }

    /// Track whether the transaction a statement belongs to ran a bulk COPY,
    /// before the statement runs (its own commit may defer the checkpoint).
    fn note_statement_start(&self, effect: StatementEffect) {
        use std::sync::atomic::Ordering;
        match effect {
            StatementEffect::Begin => {
                self.explicit_transaction.store(true, Ordering::Relaxed);
                self.bulk_copy_pending.store(false, Ordering::Relaxed);
            }
            StatementEffect::BulkCopy => self.bulk_copy_pending.store(true, Ordering::Relaxed),
            StatementEffect::End | StatementEffect::Other => {}
        }
    }

    /// A statement outside an explicit transaction, or a COMMIT/ROLLBACK,
    /// ends the transaction the COPY flag describes.
    fn note_statement_end(&self, effect: StatementEffect) {
        use std::sync::atomic::Ordering;
        if effect == StatementEffect::End {
            self.explicit_transaction.store(false, Ordering::Relaxed);
        }
        if !self.explicit_transaction.load(Ordering::Relaxed) {
            self.bulk_copy_pending.store(false, Ordering::Relaxed);
        }
    }

    // Legacy callers receive lbug::Error. A scoped context boundary must check
    // the absolute deadline around each stage to retain typed cancellation;
    // this conversion does not claim to preserve StoreError::Cancelled.
    fn admit_native(
        &self,
        mode: Mode,
        scoped_read: bool,
        checkpoint: bool,
        operation: &'static str,
    ) -> Result<NativeCallAdmission<'_, 'a>, lbug::Error> {
        // Native already serializes calls on one connection. Keep temporary
        // timer setup/call/restore atomic with that same connection's callers.
        let deadline = if scoped_read {
            READ_DEADLINE.get()
        } else {
            None
        };
        let connection_call = if let Some(deadline) = deadline {
            loop {
                match self.native_call.try_lock() {
                    Ok(guard) => break guard,
                    Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            return Err(lbug::Error::FailedQuery(
                                "native connection admission exceeded its deadline".into(),
                            ));
                        }
                        std::thread::sleep(remaining.min(std::time::Duration::from_millis(1)));
                    }
                }
            }
        } else {
            self.native_call
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        };
        let admission = self
            .native_admission
            .map(|gate| gate.acquire(mode, deadline))
            .transpose()
            .map_err(|error| lbug::Error::FailedQuery(error.to_string()))?;
        // A checkpoint waits for manual writes to finish. Holding admission
        // while another connection needs it to COMMIT would invert that wait.
        if checkpoint {
            let others = self
                .native_admission
                .map_or(0, |gate| gate.connection_count().saturating_sub(1));
            if others > 0 {
                return Err(lbug::Error::FailedQuery(format!(
                    "explicit CHECKPOINT is busy: {others} other store connection(s) are still alive; finish or close them and retry"
                )));
            }
        }
        #[cfg(test)]
        if let Some(gate) = self.native_admission {
            gate.observe(mode, if checkpoint { "checkpoint" } else { operation });
        }
        #[cfg(not(test))]
        let _ = operation;
        let mut timeout = None;
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(lbug::Error::FailedQuery(
                    "native read admission exceeded its deadline".into(),
                ));
            }
            // Round upward. Zero disables the engine timer, and rounding down
            // can interrupt a native read before the absolute deadline expires.
            let millis = remaining
                .as_millis()
                .saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0));
            let scoped_ms = millis.min(u128::from(u64::MAX)) as u64;
            let configured = self
                .configured_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            let effective = if configured == 0 {
                scoped_ms
            } else {
                scoped_ms.min(configured)
            };
            self.set_native_query_timeout(effective);
            timeout = Some(NativeTimeoutRestore { connection: self });
        }
        Ok(NativeCallAdmission {
            _timeout: timeout,
            _admission: admission,
            _connection_call: connection_call,
        })
    }

    /// Bound every later statement on this connection.
    pub fn set_query_timeout(&self, timeout_ms: u64) {
        let _call = self
            .native_call
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.configured_timeout_ms
            .store(timeout_ms, std::sync::atomic::Ordering::Relaxed);
        self.set_native_query_timeout(timeout_ms);
    }

    fn set_native_query_timeout(&self, timeout_ms: u64) {
        self.conn.set_query_timeout(timeout_ms);
        #[cfg(test)]
        self.native_timeout_ms
            .store(timeout_ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn settle(
        &self,
        result: Result<lbug::QueryResult<'a>, lbug::Error>,
    ) -> Result<StoreRows<'_, 'a>, lbug::Error> {
        use crate::error::CheckpointFailure;

        match result {
            Ok(rows) => Ok(StoreRows {
                inner: Some(rows),
                _connection: std::marker::PhantomData,
            }),
            Err(error) => {
                let message = error.to_string();
                let bulk_copy = self
                    .bulk_copy_pending
                    .load(std::sync::atomic::Ordering::Relaxed);
                match classify_checkpoint_failure(&message) {
                    Some(CheckpointFailure::WalPoisoned) => {
                        if let Some(reopen) = self.deferred {
                            reopen.flag(ReopenReason::WalPoisoned, &message);
                        }
                        Err(lbug::Error::FailedQuery(format!(
                            "the storage engine refused the write after a WAL failure; its outcome is unknown until the database reopens. Engine: {message}"
                        )))
                    }
                    Some(CheckpointFailure::ForcedCheckpointFailed)
                        if bulk_copy
                            && message
                                .to_ascii_lowercase()
                                .contains(crate::error::FROZEN_WAL_STILL_PENDING) =>
                    {
                        // This refusal occurs before a new checkpoint starts.
                        // Later failures do not establish whether copied pages
                        // reached durable storage.
                        if let Some(reopen) = self.deferred {
                            reopen.flag(ReopenReason::BulkCopyNotDurable, &message);
                        }
                        Err(lbug::Error::FailedQuery(bulk_copy_not_durable(&message)))
                    }
                    reason => {
                        if let Some(reopen) = self.deferred
                            && let Some(reason) = ReopenReason::from_checkpoint_failure(reason)
                        {
                            reopen.flag(reason, &message);
                        }
                        Err(error)
                    }
                }
            }
        }
    }
}

/// What [`GraphStore::reopen_after_deferred_checkpoint`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReopenOutcome {
    /// No deferred checkpoint is pending on this handle.
    NotNeeded,
    /// A connection is still open; try again at the next safe point.
    Busy,
    /// The handle was closed and reopened; recovery finished the checkpoint.
    Reopened,
}

/// `(device, inode)` of `path`, or `None` when it cannot be stat'ed or the
/// platform has no inode identity.
fn backing_file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// GraphStore wraps a LadybugDB database for storing and querying the code knowledge graph.
///
/// Each method creates a fresh Connection internally, which is the simplest safe pattern
/// given that Connection<'a> borrows &'a Database.
pub struct GraphStore {
    pub(crate) db: ReopenableDatabase,
    access_mode: GraphStoreAccessMode,
    /// True only for the handle a daemon opens over a materialized read-only
    /// snapshot. It is an explicit marker, not inferred from `access_mode`: a
    /// plain read-only handle on an ordinary database is not a replica and
    /// still persists its derived caches (nw-888).
    snapshot_replica: bool,
    pub(crate) pagerank_cache: Mutex<Option<HashMap<String, f64>>>,
    /// Algorithm and scope fingerprint for the scores currently held in
    /// `pagerank_cache`. It is persisted with the scores so a loader cannot
    /// confuse code-only, notes-only, unified, or parameter-incompatible
    /// ranks.
    pub(crate) pagerank_artifact_fingerprint: Mutex<Option<String>>,
    /// The parameters that produced `pagerank_artifact_fingerprint`, declared
    /// into the artifact so a reader can recompute rather than trust it
    /// (nw-147).
    pub(crate) pagerank_declared_parameters: Mutex<Option<serde_json::Value>>,
    /// Monotonic counter that bumps whenever PageRank scores change. Lets
    /// clients (the watcher, the MCP server, downstream tools) detect when
    /// their cached scores are stale without comparing entire score maps.
    pub(crate) pagerank_generation: AtomicU64,
    /// Serializes lazy PageRank computation and graph-publication cache state.
    /// `ensure_pagerank_loaded` uses it so N concurrent first-touch callers
    /// produce exactly one compute instead of N duplicate full computes
    /// (nw-029). Dirty-marker transitions, invalidation, and generation-keyed
    /// cache fills also take it so in-flight readers cannot republish stale
    /// state after an index publication transition.
    pub(crate) pagerank_compute_lock: Mutex<()>,
    /// Monotonic counter that bumps whenever the graph data changes (nodes
    /// or edges added/removed). Lets the web UI and other consumers detect
    /// when their view of the graph is stale without diffing the full graph.
    pub(crate) graph_generation: AtomicU64,
    /// Last canonical generation while an index publication is dirty. A
    /// present value means `graph_generation` is either its dirty N+1
    /// reservation or the prepared clean N+2 publication. Keeping this
    /// recovery state separate prevents an ephemeral fail-closed value from
    /// becoming a wrapping persisted counter.
    pub(crate) index_publication_generation_base: Mutex<Option<u64>>,
    /// Serializes complete marker→mutation→finalization publication lifetimes.
    /// The condition-variable state stores only an opaque owner token; lease
    /// holders never retain a mutex guard while doing graph or sidecar I/O.
    index_publication_lease: IndexPublicationLeaseCoordinator,
    /// Optional interaction memory scores keyed by node UID. When loaded,
    /// PPR's personalization vector blends a small fraction of these scores
    /// to boost nodes the user has frequently accessed.
    pub(crate) interaction_cache: Mutex<Option<HashMap<String, f64>>>,
    /// D1: how many times a ranked read found the PageRank cache empty and
    /// recomputed it. Exposed for tests through
    /// [`GraphStore::lazy_pagerank_computations`].
    pub(crate) lazy_pagerank_computes: std::sync::atomic::AtomicU64,
    /// Feature F12: optional git-activity recency scores keyed by repo-relative
    /// file path (`path -> score ∈ [0, 1]`). When loaded, `pagerank_score` is
    /// multiplied at *read* time by a clamped recency factor so dormant code is
    /// demoted relative to actively-developed code. Absent file → neutral
    /// (multiplier 1.0). Loaded from the `<db>.gitactivity.json` sidecar; never
    /// affects the PPR fixpoint.
    /// repo uid -> (repo-relative path -> recency score).
    ///
    /// The repo dimension is load-bearing: paths here are REPO-RELATIVE, so a
    /// flat map made two repos collide on every shared name (nw-233).
    pub(crate) git_activity_cache: Mutex<Option<HashMap<String, HashMap<String, f64>>>>,
    /// Feature F12: the `[ranking] git_activity_weight` to use when applying the
    /// recency multiplier. Defaults to [`crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT`]
    /// (1.2); `set_git_activity_weight` overrides it from config.
    pub(crate) git_activity_weight: Mutex<f64>,
    /// P0.2: the on-disk database path this store was opened from, when known.
    /// In-memory stores have `None`. Used to locate the `<db>.generation`
    /// sidecar so `graph_generation` can be loaded on open and persisted on
    /// mutation without callers having to thread the path through.
    pub(crate) db_path: Option<PathBuf>,
    /// `(device, inode)` of `db_path` as this handle opened it (unix only).
    /// A database file deleted or replaced under a running process kept
    /// receiving writes through the open handle — into an unlinked inode — and
    /// every one reported success. Publications compare it against the path
    /// first (see [`GraphStore::verify_backing_file`]).
    backing_identity: Mutex<Option<(u64, u64)>>,
    /// Private filesystem namespace for rebuildable sidecars owned by an
    /// in-memory graph. Keeping the TempDir alive makes in-memory stores use
    /// the same regex-v3 implementation as persistent stores without creating
    /// graph-resident postings.
    regex_ephemeral_root: Option<tempfile::TempDir>,
    pub(crate) regex_reader_pool: std::sync::Arc<crate::regex_index::RegexReaderPool>,
    /// Cached PPR adjacency graph. Holds the last-built `(uids, uid_to_idx,
    /// incoming, out_weight)` keyed on `(graph_generation, scope_hash, intent)`.
    /// Avoids rebuilding the adjacency list from DB on every PPR call when the
    /// graph has not changed between index refreshes.
    /// Held behind an `Arc` so a reader can bump a refcount and release the
    /// lock, rather than deep-copying a corpus-sized adjacency on every call
    /// (nw-180). Mirrors `symbol_name_cache`.
    pub(crate) ppr_graph_cache: Mutex<Option<std::sync::Arc<PprGraphCached>>>,
    /// Cached full symbol table for `search_symbols_by_name`. Keyed on
    /// `graph_generation`; stale entries are discarded on any reindex.
    /// Avoids full-table scans on every seed-resolution call for brain_context,
    /// flow_trace, blast_radius, etc.
    pub(crate) symbol_name_cache: Mutex<Option<Arc<crate::traverse::SymbolNameCached>>>,
    /// Reverse-adjacency snapshot used by impact traversals. The generation
    /// travels with the snapshot so a graph publication can never reuse stale
    /// adjacency, even when the old allocation has not yet been reclaimed.
    pub(crate) impact_snapshot_cache: Mutex<Option<(u64, Arc<crate::traverse::ImpactSnapshot>)>>,
    /// Single-flights the expensive first snapshot construction for each graph
    /// generation. Waiters re-check the generation-keyed cache after acquiring
    /// this lock instead of issuing duplicate full edge-table scans.
    pub(crate) impact_snapshot_compute_lock: Mutex<()>,
    /// In-memory embedding index backed by a JSON sidecar file
    /// (`<db>.embeddings`). Embeddings are stored here instead of in
    /// LadybugDB (which has no float-array column type). Loaded on open,
    /// saved on mutation via `flush_embedding_index`.
    pub(crate) embedding_index: Mutex<crate::search::EmbeddingIndex>,
    /// Why the database-owned semantic identity could not be verified at
    /// open. Graph traversal and lexical search remain usable, but every
    /// semantic read/write must fail closed until metadata is repaired.
    embedding_identity_error: Mutex<Option<String>>,
    /// LRU cache for PPR result vectors keyed by a hash of
    /// `(sorted seed_uids, damping, max_iterations, scope_hash, intent, graph_generation)`.
    /// Repeated queries with the same seeds skip the iterative PPR computation entirely.
    pub(crate) ppr_result_cache: Mutex<lru::LruCache<u64, crate::ranking::FloorWalk>>,
    /// Reason the handle needs a reopen, or zero if none is pending.
    pending_reopen: PendingReopen,
    upgrade_snapshot_skip: Option<String>,
}

/// Reasons are ordered by severity so a later deferred checkpoint cannot
/// overwrite a pending disclosure about a failed bulk load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ReopenReason {
    FrozenWalPending = 1,
    ForcedCheckpointFailed = 2,
    BulkCopyNotDurable = 3,
    WalPoisoned = 4,
}

impl ReopenReason {
    fn from_checkpoint_failure(failure: Option<crate::error::CheckpointFailure>) -> Option<Self> {
        use crate::error::CheckpointFailure;

        match failure {
            Some(CheckpointFailure::FrozenWalPending) => Some(Self::FrozenWalPending),
            Some(CheckpointFailure::ForcedCheckpointFailed) => Some(Self::ForcedCheckpointFailed),
            Some(CheckpointFailure::WalPoisoned) => Some(Self::WalPoisoned),
            _ => None,
        }
    }
}

#[derive(Default)]
struct PendingReopen {
    reason: std::sync::atomic::AtomicU8,
    first_poison: Mutex<Option<String>>,
}

impl PendingReopen {
    fn flag(&self, reason: ReopenReason, message: &str) {
        if reason == ReopenReason::WalPoisoned {
            self.first_poison
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_or_insert_with(|| crate::error::redact_build_paths(message));
        }
        let previous = self
            .reason
            .fetch_max(reason as u8, std::sync::atomic::Ordering::Release);
        if previous < reason as u8 {
            tracing::warn!(
                ?reason,
                "storage engine needs recovery on reopen: {message}"
            );
        }
    }

    fn reason(&self) -> Option<ReopenReason> {
        let value = self.reason.load(std::sync::atomic::Ordering::Acquire);
        match value {
            1 => Some(ReopenReason::FrozenWalPending),
            2 => Some(ReopenReason::ForcedCheckpointFailed),
            3 => Some(ReopenReason::BulkCopyNotDurable),
            4 => Some(ReopenReason::WalPoisoned),
            _ => None,
        }
    }

    fn clear(&self) {
        *self
            .first_poison
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        self.reason.store(0, std::sync::atomic::Ordering::Release);
    }
}

/// Capability fixed by the constructor that opened a [`GraphStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphStoreAccessMode {
    ReadWrite,
    ReadOnly,
    /// Read-only access to a database an OLDER storage engine built, admitted
    /// only by [`GraphStore::open_legacy_engine_read_only`] so a rebuild or a
    /// restore can read what it needs to replace it. Every identity read on
    /// such a handle scans instead of using a primary-key lookup.
    LegacyEngineReadOnly,
}

/// Persistent identity of one NestWeaver brain and its current publication
/// slot. These IDs describe the data, not the configured instance name or the
/// database path used for daemon runtime files.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublicationIdentity {
    pub brain_uuid: String,
    pub publication_uuid: String,
}

impl PublicationIdentity {
    /// Create the identity for a brand-new logical brain.
    pub fn new_brain() -> Self {
        Self {
            brain_uuid: uuid::Uuid::new_v4().to_string(),
            publication_uuid: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Create a fresh publication slot for this same logical brain.
    ///
    /// The current publication UUID is deliberately not retained: a staged
    /// rebuild is a different complete graph/artifact lineage even though it
    /// represents the same user data.
    pub fn next_publication(&self) -> Result<Self, StoreError> {
        self.validate()?;
        let next = Self {
            brain_uuid: self.brain_uuid.clone(),
            publication_uuid: uuid::Uuid::new_v4().to_string(),
        };
        next.validate()?;
        Ok(next)
    }

    /// Validate both UUIDs and the invariant that the two identities differ.
    pub fn validate(&self) -> Result<(), StoreError> {
        let parse = |name: &str, value: &str| {
            let parsed = uuid::Uuid::parse_str(value).map_err(|error| {
                StoreError::Query(format!("invalid {name} metadata '{value}': {error}"))
            })?;
            if parsed.is_nil() {
                return Err(StoreError::Query(format!(
                    "invalid {name} metadata: nil UUID is not a data identity"
                )));
            }
            Ok(parsed)
        };
        let brain_uuid = parse("brain_uuid", &self.brain_uuid)?;
        let publication_uuid = parse("publication_uuid", &self.publication_uuid)?;
        if brain_uuid == publication_uuid {
            return Err(StoreError::Query(
                "brain_uuid and publication_uuid must be distinct".to_string(),
            ));
        }
        Ok(())
    }
}

/// The instance the DATA in this database was written under.
///
/// nw-246. Instance id is interpolated into every `repo_uid`, `vault_uid` and
/// `project_uid`, so it is a property OF THE DATA — but it was re-derived from
/// ambient inputs on every invocation: a db-path hash in 7.0.0, the literal
/// `"default"` in 8.0.0. Changing the derivation therefore silently
/// RE-IDENTIFIED existing data, forking a graph in place: two repo rows for one
/// path, two UIDs per symbol, `stale-check` permanently non-zero, and
/// `prune-stale` unable to clean it because nothing was actually orphaned.
///
/// Storing it is the same shape `PublicationIdentity` already uses for
/// `brain_uuid` — mint once at creation, keep it in the database, read it
/// thereafter, refuse on disagreement. That is also the established pattern
/// outside this codebase: PostgreSQL's `system_identifier`, Terraform's state
/// `lineage`, Kafka's `cluster.id`, etcd's cluster id. etcd states the
/// precedence rule most plainly — consult the WAL first, and fall back to
/// ambient flags ONLY when there is no WAL.
const DATA_INSTANCE_ID_META_KEY: &str = "instance.data_instance_id";

const BRAIN_UUID_META_KEY: &str = "publication.brain_uuid";
const PUBLICATION_UUID_META_KEY: &str = "publication.publication_uuid";

/// Authoritative embedding state captured while the in-memory embedding mutex
/// remained held for the complete flush/metadata/count/stage operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingSnapshotState {
    pub model_id: String,
    pub dimension: u32,
    pub count: u64,
}

/// Lease retaining the embedding mutex after the snapshot artifact and its
/// metadata have been captured. Snapshot callers keep this alive through the
/// graph checkpoint and remaining artifact staging.
pub struct EmbeddingSnapshotLease<'a> {
    state: EmbeddingSnapshotState,
    _guard: std::sync::MutexGuard<'a, crate::search::EmbeddingIndex>,
}

impl EmbeddingSnapshotLease<'_> {
    pub fn state(&self) -> &EmbeddingSnapshotState {
        &self.state
    }
}

/// True if `msg` is lbug's stale-checkpoint open failure. A crash/OOM/SIGKILL
/// during lbug's WAL auto-checkpoint (which fires as the WAL grows mid-index, and
/// also during a backup) can leave a `<db>.wal.checkpoint` whose embedded database
/// id no longer matches, plus an empty `<db>.shadow`. Every subsequent open — read
/// OR write — then fails with "Database ID for temporary file '<db>.wal.checkpoint'
/// does not match the current database. … please delete this file and restart",
/// crash-looping the daemon until a human deletes it.
fn is_stale_checkpoint_error(msg: &str) -> bool {
    msg.contains("wal.checkpoint") && msg.contains("does not match")
}

/// Atomically move an artifact without replacing an earlier quarantine.
/// Unsupported platforms or filesystems fail closed.
fn move_aside_without_replacing(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let result = {
        use std::os::unix::ffi::OsStrExt;
        let path = |p: &Path| {
            std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL")
            })
        };
        let source = path(source)?;
        let destination = path(destination)?;
        // SAFETY: both C strings are NUL-terminated and remain alive for the call.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        // SAFETY: both C strings are NUL-terminated and remain alive for the call.
        #[cfg(target_os = "macos")]
        let result =
            unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let result = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace rename is unsupported on this platform",
    ));
    result.inspect_err(|error| {
        tracing::warn!(
            source = %source.display(),
            destination = %destination.display(),
            %error,
            "leaving recovery artifact in place because quarantine failed"
        );
    })
}

/// Move the stale checkpoint log aside, never delete it, and only in the exact
/// signature of an aborted checkpoint: `.shadow` absent or empty. A non-empty
/// shadow could belong to a live mid-checkpoint writer; never touch that.
/// Returns where the log went (worth a retry).
///
/// WHY MOVE IT ASIDE. The ID-mismatch error this keys on comes from LadybugDB 0.21's
/// frozen-log branch for a log WITHOUT a CHECKPOINT record
/// (`WALReplayer::replayFrozenWAL` in `src/storage/wal/wal_replayer.cpp`), and
/// that branch holds committed-but-unapplied records. The engine removes
/// `.shadow` itself on that branch BEFORE comparing IDs, so "shadow absent or
/// empty" proves nothing about whether the log is worthless; only the engine's
/// ID comparison does. If that comparison were ever wrong, a delete would
/// destroy committed data. A timestamped quarantine keeps every byte.
///
/// DECLINES ON DOUBT. A `.shadow` whose size or existence cannot be determined
/// (permissions, a symlink loop) is treated as possibly live, not as empty.
///
/// nw-373: mutation requires a matching borrowed [`DbWriteLease`]. The lease is
/// held across the failed open, artifact inspection/rename, and retry; missing
/// or sibling authority leaves every byte untouched.
fn quarantine_stale_checkpoint(path: &Path, authority: Option<&DbWriteLease>) -> Option<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    quarantine_stale_checkpoint_at(path, authority, stamp)
}

fn quarantine_stale_checkpoint_at(
    path: &Path,
    authority: Option<&DbWriteLease>,
    stamp: u64,
) -> Option<PathBuf> {
    if !authority.is_some_and(|authority| authority.authorizes(path)) {
        return None;
    }
    let shadow = PathBuf::from(format!("{}.shadow", path.display()));
    let checkpoint = PathBuf::from(format!("{}.wal.checkpoint", path.display()));
    let shadow_empty = match std::fs::metadata(&shadow) {
        Ok(metadata) => metadata.len() == 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // `metadata` follows symlinks: a dangling or looping link reads as
            // NotFound or an error; only a plain absence counts as absent.
            match std::fs::symlink_metadata(&shadow) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                _ => return None,
            }
        }
        Err(_) => return None,
    };
    if !shadow_empty || !matches!(checkpoint.try_exists(), Ok(true)) {
        return None;
    }
    let aside = PathBuf::from(format!("{}.wal.checkpoint.stale-{stamp}", path.display()));
    move_aside_without_replacing(&checkpoint, &aside).ok()?;
    // An empty shadow holds no pages; keep it beside the log it came with.
    if matches!(shadow.try_exists(), Ok(true)) {
        let shadow_aside = PathBuf::from(format!("{}.shadow.stale-{stamp}", path.display()));
        let _ = move_aside_without_replacing(&shadow, &shadow_aside);
    }
    Some(aside)
}

/// Open an lbug database, auto-recovering once from a stale WAL checkpoint left by
/// a prior crash (see [`is_stale_checkpoint_error`]). This turns what was a full
/// read+write outage requiring manual `rm` into a transparent self-heal.
/// Build the engine `SystemConfig`, applying corruption/crash hardening and
/// operator overrides on top of the library defaults.
///
/// nw-073: the engine's `optimisticRead` dereferences a raw buffer-page pointer
/// inside a lock-free loop; the reader-count pinning that would protect it is
/// gated behind a compile flag (`BM_MALLOC`) that native builds don't set, and
/// the only fallback is Windows-only. So on native builds a page eviction
/// racing a concurrent read is an unguarded SIGSEGV — observed during large
/// batch inserts (a full vault re-index) that create buffer pressure while the
/// engine's internal index-builder pool is still appending. The race needs
/// concurrency; bounding the engine thread pool removes it. Because our own
/// hot query path is application-level BFS + point lookups (not engine-parallel
/// analytical joins), a bounded pool costs query latency little while closing
/// the index-time crash window.
///
/// Overridable per-operator:
///   NESTWEAVER_LBUG_MAX_THREADS       engine thread-pool size (0 = library auto)
///   NESTWEAVER_LBUG_MAX_DB_SIZE       max database size in bytes; also bounds the
///                                     per-open virtual address reservation, so a
///                                     smaller value allows more concurrent opens
///   NESTWEAVER_LBUG_BUFFER_POOL_BYTES buffer pool size in bytes (0 = auto);
///                                     a larger pool avoids eviction (and thus
///                                     the race) when the working set fits.
///   NESTWEAVER_LBUG_AUTO_CHECKPOINT   "0"/"false"/"off" defers WAL-size-triggered
///                                     checkpoints; mandatory COPY checkpoints
///                                     still run so acknowledged rows survive
///                                     strict replay (nw-issues.10).
/// Virtual address space each open reserves when nothing bounds it.
///
/// nw-241. lbug's default is 8 TiB, and every open reserves that much VA, so
/// concurrent opens exhaust the address space and fail with
/// `Buffer manager exception: Mmap for size 8796093022208 failed` — an error
/// that reads like a snapshot bug and lands on whichever unrelated test was
/// running.
///
/// `.cargo/config.toml` has bounded this for years, and its own comment names
/// the gap: "NOT set for released binaries — cargo only injects this into
/// processes it spawns." So the TEST SUITE was protected and the SHIPPED BINARY
/// was not — the mitigation existed and never reached a user. Same shape as
/// nw-234 and the embed flush: a fix applied to the surface that did not need
/// it.
///
/// 64 GiB is far above any realistic graph (the largest here is megabytes) and
/// 128x below the default, so exhausting VA would take thousands of concurrent
/// opens rather than dozens. Overridable, so a genuinely enormous brain can
/// raise it.
pub const DEFAULT_MAX_DB_SIZE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Enforced at COMPILE TIME, and deliberately not in a test.
///
/// Both operands are constants, so a runtime `assert!` could never fail —
/// clippy names that `assertions_on_constants`, and it is a hollow guard of
/// exactly the shape this review has been cataloguing. A `const` block fails
/// the BUILD instead: it cannot be skipped, cannot pass vacuously, and does not
/// depend on anyone running a test.
///
/// Outside `#[cfg(test)]` on purpose. Inside one it would only be evaluated for
/// test builds, so a release build could carry a bound that violates it — which
/// is the same "the guard did not reach the shipping surface" mistake nw-241
/// itself is about.
const _: () = {
    const LBUG_DEFAULT: u64 = 8_796_093_022_208; // 8 TiB, from the mmap error
    const ONE_GIB: u64 = 1024 * 1024 * 1024;
    // Within 64x of lbug's default barely moves the concurrency ceiling.
    assert!(DEFAULT_MAX_DB_SIZE_BYTES < LBUG_DEFAULT / 64);
    // Too low a bound caps a legitimately large brain.
    assert!(DEFAULT_MAX_DB_SIZE_BYTES >= 32 * ONE_GIB);
};

fn env_u64(key: &str) -> Option<u64> {
    nestweaver_schema::env::env_parse::<u64>(key)
}

/// The address-space bound EVERY open needs, write-capable or not.
///
/// nw-240: `hardened_system_config` reached only the three read-write opens.
/// `open_read_only` and `in_memory` — 46 and 374 call sites — took a bare
/// `SystemConfig::default()` and therefore the 8 TiB reservation.
///
/// Deliberately does NOT bound `max_num_threads`. That has a real query-latency
/// cost on read paths, and while it is the leading hypothesis for the nw-238
/// crash it is a hypothesis, not a finding — it belongs in a change that
/// measures it.
fn bounded_system_config() -> lbug::SystemConfig {
    lbug::SystemConfig::default()
        // LadybugDB 0.23 uses native defaults when these options are absent.
        .throw_on_wal_replay_failure(true)
        .enable_multi_writes(false)
        .max_db_size(env_u64("NESTWEAVER_LBUG_MAX_DB_SIZE").unwrap_or(DEFAULT_MAX_DB_SIZE_BYTES))
        // nw-240 / nw-238: the engine thread bound now applies to READ opens
        // too, not only write-capable ones.
        //
        // Two independent crash captures — 2026-08-26 07:49 and 15:29, on
        // different SHAs and different builds — carry the identical faulting
        // stack: a NULL deref (KERN_INVALID_ADDRESS at 0x0) in
        // `VectorVersionInfo::getSelVectorForScan` -> `VersionInfo::getSelVectorToScan`
        // -> `ChunkedNodeGroup::scan` -> `NodeTableScanState::scanNext`, reached
        // from `ScanNodeTable::getNextTuplesInternal` on an lbug worker thread.
        //
        // That is MVCC version-chain traversal during a PARALLEL NODE-TABLE
        // SCAN — squarely a read path. `hardened_system_config` bounded threads
        // only on the three read-write opens, so `open_read_only` and
        // `in_memory` (46 and 374 call sites) ran the very pool that faulted at
        // full parallelism, and NESTWEAVER_LBUG_MAX_THREADS could not reach it.
        //
        // NOTE THE STATUS OF THIS CHANGE: it is a MEASURED EXPERIMENT, not a
        // proven fix. The crash is intermittent at roughly 11% per run (2 in 18
        // pooled), so a handful of clean runs proves nothing — 40 consecutive
        // clean runs are needed to put a false pass under 1%. If it only
        // REDUCES the rate rather than eliminating it, that is a different
        // finding and the bar has to be recomputed from the new rate.
        .max_num_threads(engine_max_threads())
}

/// The engine thread bound, read from the environment ONCE per process.
///
/// nw-265. Since nw-240 EVERY store open in the binary routes through
/// `bounded_system_config`, so this key is read by `open_read_only` and
/// `in_memory` too — 46 and 374 call sites. Re-reading a process-global on
/// every open means any writer anywhere in the process can hand the parallel
/// scan pool that nw-240 exists to REMOVE to every store opened after it. A
/// unit test did exactly that: it set the key to `4` mid-run under cargo's
/// multithreaded harness, and a sibling test opening 64 stores concurrently sat
/// in that window.
///
/// Latching also removes the read side of a documented data race. Rust 2024
/// marks `set_var` unsafe because concurrent `setenv`/`getenv` is UB, not
/// merely untidy.
///
/// This is configuration: its value is fixed for the process lifetime in every
/// real deployment. Reading it as if it were dynamic bought nothing and cost
/// the mitigation. NOTE the default of `1` lives HERE, in code — NOT in
/// `.cargo/config.toml`, whose `[env]` block sets only `LBUG_BUILD_FROM_SOURCE`
/// and `NESTWEAVER_LBUG_MAX_DB_SIZE`.
fn engine_max_threads() -> u64 {
    static LATCHED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LATCHED.get_or_init(|| {
        parse_max_threads(std::env::var("NESTWEAVER_LBUG_MAX_THREADS").ok().as_deref())
    })
}

/// Parse the thread bound out of an override, defaulting to the value that
/// closes the nw-073 eviction-vs-read race.
///
/// Split out so the parse paths are testable WITHOUT mutating a global that
/// every store open in the binary reads. That is the whole property the test
/// this replaces was reaching for.
fn parse_max_threads(raw: Option<&str>) -> u64 {
    nestweaver_schema::env::parse_env_value::<u64>("NESTWEAVER_LBUG_MAX_THREADS", raw).unwrap_or(1)
}

fn hardened_system_config() -> lbug::SystemConfig {
    // Default engine threads. Env override wins; else a conservative bound that
    // removes the eviction-vs-read race the crash needs. `1` is the only value
    // that fully eliminates it; keep it the default on the write path and let
    // ops raise it if they measure a query-latency cost on their workload.
    // The thread bound now lives in `bounded_system_config`, so write and read
    // opens share ONE rule rather than two that drifted apart.
    let mut cfg = bounded_system_config();
    if let Some(bytes) = env_u64("NESTWEAVER_LBUG_BUFFER_POOL_BYTES") {
        cfg = cfg.buffer_pool_size(bytes);
    }
    // nw-137: each open reserves virtual address space proportional to
    // `max_db_size`, so many concurrent opens exhaust it — the engine's own
    // test config bounds this value with the comment "it limits the number of
    // databases which can be open in a single process". Our test suite opens
    // dozens of stores at default parallelism and hit exactly that, failing
    // unrelated tests with an mmap error that reads like a snapshot bug.
    // The bound itself now lives in `bounded_system_config`, applied above, so
    // it reaches read-only and in-memory opens too rather than the write path
    // alone.
    if let Ok(v) = std::env::var("NESTWEAVER_LBUG_AUTO_CHECKPOINT") {
        let on = !matches!(v.trim(), "0" | "false" | "off");
        if !matches!(v.trim(), "0" | "false" | "off" | "1" | "true" | "on") {
            nestweaver_schema::env::warn_invalid_env_once(
                "NESTWEAVER_LBUG_AUTO_CHECKPOINT",
                &v,
                "expected 0/false/off or 1/true/on (treated as on)",
            );
        }
        if on {
            cfg = cfg.auto_checkpoint(true);
        } else {
            // LadybugDB 0.23.1 suppresses the *mandatory* COPY_FROM
            // checkpoint when autoCheckpoint is false (client_context.cpp).
            // Its COPY_TABLE WAL record contains no row redo; recovery's
            // replayCopyTableRecord is a no-op. Disable only the optional
            // WAL-size trigger, leaving the native forced checkpoint and
            // its commit failure reporting intact. The Rust API accepts a
            // signed threshold; i64::MAX is beyond any supported WAL size.
            cfg = cfg.auto_checkpoint(true).checkpoint_threshold(i64::MAX);
        }
    }
    #[cfg(test)]
    if CHECKPOINT_EVERY_COMMIT.with(std::cell::Cell::get) {
        cfg = cfg.auto_checkpoint(true).checkpoint_threshold(0);
    }
    cfg
}

#[cfg(test)]
thread_local! {
    /// Test-only: make every commit auto-checkpoint, so a pending frozen log
    /// surfaces the engine's post-commit refusal on an ordinary write.
    static CHECKPOINT_EVERY_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A `SIGKILL`ed daemon can leave `<db>.wal` behind with NO `<db>.shadow`
/// alongside it. lbug's read-write open then fails with an IO exception naming
/// the absent shadow file, and because that text ends in "No such file or
/// directory" the CLI's diagnostic heuristic read it as a MISSING DATABASE and
/// told the user to create one over the top of their data (nw-126).
///
/// This is a different shape from [`is_stale_checkpoint_error`], which matches
/// a checkpoint mismatch rather than an orphaned log, so the existing recovery
/// arm never fired.
fn is_orphaned_wal_error(msg: &str) -> bool {
    msg.contains(".shadow") && msg.to_lowercase().contains("no such file")
}

/// Move an orphaned `<db>.wal` aside so the next open can proceed.
///
/// Deliberately preserved, never discarded: a WAL can in principle hold committed
/// work, and destroying it to fix an outage would trade one data-loss story for
/// another. Quarantining is reversible and leaves the evidence in place.
///
/// Only acts on the exact orphan signature — `.wal` present AND `.shadow`
/// absent AND no frozen `.wal.checkpoint`. A `.wal` with its `.shadow` intact
/// is a normal recoverable log, and a `.wal` beside a frozen checkpoint log is
/// an interrupted checkpoint whose active log holds later commits; both must be
/// left for the engine.
///
/// nw-373: like stale-checkpoint cleanup, the rename requires an exact borrowed
/// [`DbWriteLease`]. A read-write engine open is not itself authority because
/// it cannot close the check-then-act window around this filesystem mutation.
fn quarantine_orphaned_wal(path: &Path, authority: Option<&DbWriteLease>) -> Option<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    quarantine_orphaned_wal_at(path, authority, stamp)
}

fn quarantine_orphaned_wal_at(
    path: &Path,
    authority: Option<&DbWriteLease>,
    stamp: u64,
) -> Option<PathBuf> {
    if !authority.is_some_and(|authority| authority.authorizes(path)) {
        return None;
    }
    let wal = PathBuf::from(format!("{}.wal", path.display()));
    let shadow = PathBuf::from(format!("{}.shadow", path.display()));
    let frozen = PathBuf::from(format!("{}.wal.checkpoint", path.display()));
    // `try_exists` separates "absent" from "could not tell"; anything but a
    // definite answer for all three declines, because moving a log on a guess
    // is how committed writes are lost. (LadybugDB 0.21 no longer fails an
    // open on a log with no `.shadow`, so this arm rarely fires; it stays for
    // the engine versions and shapes that still do.)
    if !matches!(
        (wal.try_exists(), shadow.try_exists(), frozen.try_exists()),
        (Ok(true), Ok(false), Ok(false))
    ) {
        return None;
    }
    let quarantined = PathBuf::from(format!("{}.wal.orphaned-{stamp}", path.display()));
    move_aside_without_replacing(&wal, &quarantined)
        .ok()
        .map(|()| quarantined)
}

/// The frozen-log state whose pages the data file already holds.
///
/// LadybugDB 0.21 checkpoints in this order (`logCheckpointAndApplyShadowPagesForStorage`
/// in `src/storage/checkpointer.cpp`, `ShadowFile::clear` in
/// `src/storage/shadow_file.cpp`): write a CHECKPOINT record to the frozen log
/// `<db>.wal.checkpoint`, apply the shadow pages to the data file, truncate and
/// unlink `<db>.shadow`, and only then remove the frozen log. A crash between
/// the unlink and the removal leaves a frozen log ending in CHECKPOINT with no
/// `.shadow`. On the next open `WALReplayer::replayFrozenWAL` sees the
/// CHECKPOINT record and calls `ShadowFile::replayShadowPageRecords`, which
/// fails to open the missing `.shadow` ("Cannot open file <db>.shadow: No such
/// file or directory"). Frozen-log replay runs BEFORE the active log, so that
/// error with the frozen log present can only come from this branch.
///
/// The pages were applied before the shadow was unlinked, so moving ONLY the
/// frozen log aside loses nothing, while the active `<db>.wal` holds writes
/// committed after the checkpoint began and must stay. Shipped as a targeted
/// diagnostic naming that one move, not as an automatic arm. Returns the
/// frozen log's path when the state matches exactly; declines on any doubt.
///
/// THE ZERO-LENGTH `.shadow` VARIANT is the same state, and the upstream code
/// proves it. `ShadowFile::clear` truncates the shadow to zero bytes
/// (`resetToZeroPagesAndPageCapacity`, `src/storage/file_handle.cpp`) and only
/// then unlinks it, so a crash between the two leaves a zero-byte `.shadow`.
/// `clear` runs only after `ShadowFile::applyShadowPages` has written every
/// page AND `syncFile`d the data file (`src/storage/shadow_file.cpp`), and the
/// CHECKPOINT record is logged only after `shadowFile.flushAll`, so a frozen log
/// that ends in CHECKPOINT never sits beside a shadow that was merely created
/// and not yet written. The only other truncation, `ShadowFile::reset`, runs
/// after `clearFrozenWAL` (`src/storage/checkpointer.cpp`), when no frozen log
/// remains. On open, the replay reads the header page of the empty file: POSIX
/// `readFromFile` accepts a short read that ends at end-of-file
/// (`src/common/file_system/local_file_system.cpp`), the zero-initialised
/// header carries a zero database id, and `FileDBIDUtils::verifyDatabaseID`
/// fails with "Database ID for temporary file '<db>.shadow' does not match the
/// current database". With a frozen log present and that exact message, moving
/// the frozen log aside is again the one safe remedy; the engine then removes
/// the empty shadow itself (`WALReplayer::replay`).
fn frozen_checkpoint_already_applied(path: &Path, msg: &str) -> Option<PathBuf> {
    let frozen = PathBuf::from(format!("{}.wal.checkpoint", path.display()));
    let shadow = PathBuf::from(format!("{}.shadow", path.display()));
    if !matches!(frozen.try_exists(), Ok(true)) {
        return None;
    }
    let shadow_state = std::fs::symlink_metadata(&shadow);
    let matches_state = match shadow_state {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => is_orphaned_wal_error(msg),
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {
            let shadow_name = format!("{}.shadow", path.display());
            msg.contains(&shadow_name) && msg.contains("does not match the current database")
        }
        _ => false,
    };
    matches_state.then_some(frozen)
}

/// Turn a failed open into a `StoreError`, consulting the write lease when — and
/// only when — the caller could not be the process holding it.
///
/// nw-404. The veto (`from_engine_message_for_db`) exists because a live
/// writer's partially-appended WAL tail and a genuinely damaged log produce the
/// SAME engine sentence, and the remedy for the second destroys the first. But
/// `flock` carries no holder identity, so the probe cannot tell "someone else is
/// writing" from "I am writing": the daemon takes the lease for its whole life
/// (`server.rs`, before it ever opens the store) and every `--no-daemon` writer
/// takes it through `require_exclusive_store_access`. Asked blindly, the probe
/// would answer "a live writer holds it" to the writer itself, and a genuinely
/// corrupt database would fail daemon boot with a contention message instead of
/// the corruption runbook — trading nw-404's false alarm for a silent one, on the
/// exact recovery path nw-332's outage needed.
///
/// `read_write` is a STRUCTURAL PROXY for "not the holder", and it is
/// APPROXIMATE — an earlier version of this docblock called it "exact rather
/// than approximate" and that claim was wrong in both directions. What is true:
/// lbug takes its own write lock on the database file for a read-write open, so
/// a read-write open by a NON-holder while someone else is writing fails with
/// "Could not set lock" and never reaches a WAL verdict, which is why
/// `read_write: true` can safely skip the veto. What is NOT true is the
/// converse — `read_write: false` does not mean "this open cannot be the
/// writer". [`GraphStore::migrate_for_read_only`] passes `false` for an open
/// that is fully write-capable (deliberately, to keep the orphaned-WAL
/// quarantine arm shut), and nothing stops a caller from taking the lease and
/// then opening read-only: `nestweaver brain reindex-search` does exactly that.
///
/// The exact answer is `error::note_self_held_write_lease`, the process-local
/// self-ownership latch nw-404's review added, which
/// `live_writer_holds_write_lease` consults BEFORE the `flock` probe. It is what
/// stops a self-held lease from suppressing a real `db_wal_corrupt` and blaming
/// a process that does not exist. This gate stays as the second layer: it is
/// free, and it holds even for a lease taken by a path that never armed the
/// latch.
///
/// The canonical store-level lease producer arms that latch after acquiring all
/// OS authorities and stores its guard in `DbWriteLease`, so latch and lease
/// share one lifetime for daemon and direct-CLI callers alike.
fn open_failure(path: &Path, message: String, read_write: bool) -> StoreError {
    if read_write {
        // nw-346: the frame that knows WHICH database failed attaches the path,
        // so no caller has to guess one from prose.
        return StoreError::from_engine_message(message).with_db_path(path);
    }
    StoreError::from_engine_message_for_db(message, path)
}

/// Rewrite `<db>.engine-format` after the read-only probe verified the Meta
/// marker. Best effort: the marker is inside the database, so a failed write
/// degrades to one more probe on the next open, never a refusal.
fn stamp_engine_format_sidecar(path: &Path) {
    if let Err(error) = crate::engine_format::write_sidecar(path) {
        tracing::warn!(
            "could not write the engine-format marker {}: {error}; the next open \
             re-derives it from the database",
            crate::engine_format::sidecar_path(path).display()
        );
    }
}

/// Read the engine-format `Meta` row through a READ-ONLY open, by a full scan
/// (never a primary-key lookup, see [`GraphStore::meta_value_by_scan`]).
/// Called only when no crash debris is present, so the open replays nothing.
/// Refuses when the marker is absent or incompatible.
fn probe_engine_format_marker(path: &Path) -> Result<(), StoreError> {
    use crate::engine_format::{ENGINE_FORMAT_META_KEY, ENGINE_FORMAT_VALUE};
    let db = lbug::Database::new(path, bounded_system_config().read_only(true))
        .map_err(|error| open_failure(path, error.to_string(), false))?;
    let marker = {
        let conn = lbug::Connection::new(&db)
            .map(StoreConnection::unguarded)
            .map_err(|error| open_failure(path, error.to_string(), false))?;
        match GraphStore::meta_value_by_scan(&conn, ENGINE_FORMAT_META_KEY) {
            Ok(marker) => marker,
            // No `Meta` table at all: no marker, and not a NestWeaver graph
            // this engine built.
            Err(error)
                if error.to_string().contains("Meta")
                    && error.to_string().to_lowercase().contains("does not exist") =>
            {
                None
            }
            // Anything else (a damaged file, say) is reported as itself, never
            // disguised as a format question.
            Err(error) => return Err(open_failure(path, error.to_string(), false)),
        }
    };
    drop(db);
    match marker {
        Some(value) if value == ENGINE_FORMAT_VALUE => Ok(()),
        Some(value) => Err(crate::engine_format::rebuild_required(
            path,
            format!("records an engine format this build does not recognise ({value:?})"),
        )),
        None => Err(crate::engine_format::rebuild_required(
            path,
            crate::engine_format::NO_MARKER_REASON,
        )),
    }
}

/// The reason a database whose sidecar and in-database marker disagree is
/// refused.
fn disagreeing_marker_reason(path: &Path) -> String {
    format!(
        "has an engine-format sidecar ({}) but no matching engine-format marker inside \
         it, so the two disagree (the sidecar may be left over from a different database) \
         and its format cannot be trusted",
        crate::engine_format::sidecar_path(path).display()
    )
}

/// Open an lbug database, auto-recovering once from crash debris that would
/// otherwise make it permanently unopenable.
///
/// `read_write` still selects diagnostics and forbids all recovery from a
/// read-only open. Actual filesystem recovery additionally requires an exact
/// `recovery_authority`, borrowed across this complete attempt and retry.
use crate::error::classify_checkpoint_failure;

fn open_lbug_with_recovery(
    path: &Path,
    read_write: bool,
    recovery_authority: Option<&DbWriteLease>,
    make_config: impl Fn() -> lbug::SystemConfig,
    upgrade_skip: Option<&mut Option<String>>,
) -> Result<lbug::Database, StoreError> {
    // nw-285. Every arm below inspects an `Err` that `lbug::Database::new`
    // RETURNED. A corrupt on-disk index makes the vendored C++ dereference
    // garbage and take the process down with SIGSEGV instead — so no arm here
    // can ever fire for it, and the user saw exit 139 with zero output. The
    // guard does not survive the fault; it makes the death attributable. See
    // `open_crash_guard` for why a header check and an out-of-process probe
    // were both rejected.
    let _crash_guard = crate::open_crash_guard::arm(path);
    // A bare writable open must honor a cooperating owner's inode anchor too.
    // The legacy engine process lock can disappear when that owner closes an
    // ancillary graph descriptor (for example, staging a backup).
    if read_write
        && recovery_authority.is_none()
        && !crate::write_lease::current_process_claims_write_lease(path)
        && crate::write_lease::wait_for_database_inode_writer_state(path)
            == crate::write_lease::WriteLeaseState::Held
    {
        return Err(StoreError::Database(format!(
            "another process holds writer authority for {}",
            path.display()
        )));
    }
    // Refuse a database an older storage engine built BEFORE the engine sees
    // it: a writable open replays the log and checkpoints it into the file.
    let precheck = crate::engine_format::check(path)?;
    let needs_marker = precheck == crate::engine_format::Precheck::NeedsProbe;
    // A clean database must prove its marker before a writable open or the
    // creation of a rollback snapshot. When crash debris prevents a clean
    // probe, a current sidecar allows the existing snapshot and recovery path.
    let verify_sidecar = read_write
        && precheck == crate::engine_format::Precheck::Current
        && crate::engine_format::debris_present(path).is_none();
    if needs_marker || verify_sidecar {
        let probe = probe_engine_format_marker(path);
        // Closing the probe's descriptor releases process-scoped POSIX
        // locks. Restore writer exclusion before any write or return.
        GraphStore::rearm_borrowed_authority(path, recovery_authority)?;
        match probe {
            Err(StoreError::RebuildRequired { .. }) if verify_sidecar => {
                return Err(crate::engine_format::rebuild_required(
                    path,
                    disagreeing_marker_reason(path),
                ));
            }
            result => result?,
        }
    }
    if let (Some(lease), Some(upgrade_skip)) = (recovery_authority, upgrade_skip) {
        use crate::storage_upgrade::SnapshotOutcome;

        match crate::storage_upgrade::prepare_snapshot(path, lease) {
            SnapshotOutcome::Created {
                path: snapshot,
                bytes,
            } => {
                tracing::warn!(
                    database = %path.display(), rollback = %snapshot.display(), bytes,
                    target_format = crate::storage_upgrade::TARGET_FORMAT,
                    "the first writable LadybugDB checkpoint upgrades the storage format; use an old-binary backup to downgrade"
                );
            }
            SnapshotOutcome::Skipped { reason } => {
                tracing::error!(database = %path.display(), %reason, "proceeding without a confirmed rollback copy for the LadybugDB storage upgrade");
                *upgrade_skip = Some(reason);
            }
            SnapshotOutcome::NotNeeded | SnapshotOutcome::Existing { .. } => {}
        }
    }
    if read_write && needs_marker {
        // Keep the rollback copy faithful to the state before the probe.
        stamp_engine_format_sidecar(path);
    }
    // A fresh file is claimed for this engine BEFORE the engine writes to it,
    // and a failure to record that is an error. If the create then fails the
    // claim is withdrawn, so a stray sidecar can never vouch for a file that
    // appears at this path later.
    let fresh = read_write && precheck == crate::engine_format::Precheck::Fresh;
    if fresh {
        crate::engine_format::write_sidecar(path).map_err(|error| {
            StoreError::Database(format!(
                "could not record the storage-engine format for the new database {} \
                 ({}): {error}",
                path.display(),
                crate::engine_format::sidecar_path(path).display()
            ))
        })?;
    }
    let withdraw_claim = || {
        if fresh {
            let _ = std::fs::remove_file(crate::engine_format::sidecar_path(path));
        }
    };
    let db =
        match open_engine_with_recovery_arms(path, read_write, recovery_authority, &make_config) {
            Ok(db) => db,
            Err(error) => {
                withdraw_claim();
                return Err(error);
            }
        };
    if fresh {
        // Only a create records the marker inside the database, and it does so
        // at once, before any NestWeaver write. `init_schema` repeats the same
        // `CREATE NODE TABLE IF NOT EXISTS Meta` DDL, so this cannot conflict.
        if let Err(error) = stamp_engine_format_marker(&db) {
            drop(db);
            withdraw_claim();
            return Err(error);
        }
        // Now that the file exists, bind the claim to it (device, inode).
        if let Err(error) = crate::engine_format::write_sidecar(path) {
            drop(db);
            withdraw_claim();
            return Err(StoreError::Database(format!(
                "could not record the storage-engine format for the new database {}: {error}",
                path.display()
            )));
        }
    } else if precheck == crate::engine_format::Precheck::Current {
        // The sidecar says current; the database must agree. A sidecar left
        // behind by a failed create or a deleted file must never make this
        // engine adopt whatever database appears at the path later.
        let marker = {
            let conn = StoreConnection::unguarded(lbug::Connection::new(&db)?);
            GraphStore::meta_value_by_scan(&conn, crate::engine_format::ENGINE_FORMAT_META_KEY)
                .unwrap_or(None)
        };
        if marker.as_deref() != Some(crate::engine_format::ENGINE_FORMAT_VALUE) {
            drop(db);
            return Err(crate::engine_format::rebuild_required(
                path,
                disagreeing_marker_reason(path),
            ));
        }
        // Verified by the marker inside it: a copy's sidecar is re-bound to
        // this file on its first writable open (best effort; the marker is
        // the source of truth).
        if read_write && !crate::engine_format::sidecar_names_this_file(path) {
            stamp_engine_format_sidecar(path);
        }
    }
    Ok(db)
}

/// Check a freshly opened database's graph-owned identity against `expected`,
/// reading `Meta` by scan and writing nothing. Every mismatch, absence or
/// unreadable value fails closed.
fn verify_identity_before_writes(
    path: &Path,
    db: &lbug::Database,
    expected: &PublicationIdentity,
) -> Result<(), StoreError> {
    let conn = StoreConnection::unguarded(lbug::Connection::new(db)?);
    let read = |key: &str| GraphStore::meta_value_by_scan(&conn, key).ok().flatten();
    let same = |observed: Option<String>, wanted: &str| {
        observed
            .as_deref()
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            .zip(uuid::Uuid::parse_str(wanted).ok())
            .is_some_and(|(left, right)| left == right)
    };
    let brain = read(BRAIN_UUID_META_KEY);
    let publication = read(PUBLICATION_UUID_META_KEY);
    if same(brain.clone(), &expected.brain_uuid)
        && same(publication.clone(), &expected.publication_uuid)
    {
        return Ok(());
    }
    Err(StoreError::SelectedPublicationMismatch(
        format!(
            "{} is not the selected publication: CURRENT names brain {} publication {}, the \
         graph holds brain {} publication {}. Refusing to open it (nothing was written).",
            path.display(),
            expected.brain_uuid,
            expected.publication_uuid,
            brain.as_deref().unwrap_or("<none>"),
            publication.as_deref().unwrap_or("<none>")
        )
        .into_boxed_str(),
    ))
}

/// Record the engine-format marker in a database this engine has just
/// created. See [`crate::engine_format`].
fn stamp_engine_format_marker(db: &lbug::Database) -> Result<(), StoreError> {
    let conn = StoreConnection::unguarded(lbug::Connection::new(db)?);
    conn.query(
        "CREATE NODE TABLE IF NOT EXISTS Meta(\
            key STRING, \
            value STRING, \
            PRIMARY KEY(key))",
    )
    .map_err(|e| StoreError::Query(e.to_string()))?;
    GraphStore::ensure_engine_format_marker_on(&conn)
}

/// The engine open plus the crash-recovery arms. Called only by
/// [`open_lbug_with_recovery`], after the engine-format checks.
fn open_engine_with_recovery_arms(
    path: &Path,
    read_write: bool,
    recovery_authority: Option<&DbWriteLease>,
    make_config: &impl Fn() -> lbug::SystemConfig,
) -> Result<lbug::Database, StoreError> {
    match lbug::Database::new(path, make_config()) {
        Ok(db) => Ok(db),
        Err(e) => {
            let msg = e.to_string();
            // The failed engine open just closed its database descriptor.
            // POSIX record locks are process-wide, so that close also released
            // the compatibility lock held by `DbWriteLease::_db_file`. Re-arm
            // it before any recovery mutation; if a pre-upgrade writer won the
            // gap, preserve every artifact and return the original diagnostic.
            let authority = read_write
                .then_some(recovery_authority)
                .flatten()
                .filter(|authority| authority.authorizes(path))
                .and_then(|authority| {
                    authority
                        .rearm_legacy_writer_exclusion()
                        .map(|()| authority)
                        .ok()
                });
            // LadybugDB 0.21 finishes an interrupted checkpoint during a
            // writable open; running out of disk or buffer pool there is a
            // resource failure, never corruption, and no arm below applies.
            if classify_checkpoint_failure(&msg)
                == Some(crate::error::CheckpointFailure::RecoveryCheckpointInterrupted)
            {
                return Err(StoreError::Database(
                    crate::error::recovery_checkpoint_disclosure(path, &msg),
                ));
            }
            if is_stale_checkpoint_error(&msg)
                && let Some(aside) = quarantine_stale_checkpoint(path, authority)
            {
                tracing::warn!(
                    "recovered a stale WAL checkpoint for {} (a prior crash left a \
                     .wal.checkpoint from another database id that made the DB \
                     unopenable); moved it to {} and retried — it was NOT deleted",
                    path.display(),
                    aside.display()
                );
                return lbug::Database::new(path, make_config())
                    .map_err(|e| open_failure(path, e.to_string(), read_write));
            }
            if authority.is_some()
                && is_orphaned_wal_error(&msg)
                && let Some(quarantined) = quarantine_orphaned_wal(path, authority)
            {
                tracing::warn!(
                    "recovered {} from an orphaned write-ahead log left by a prior \
                     crash (.wal present with no .shadow, which made the database \
                     unopenable on every path); moved it to {} and retried — it was \
                     NOT deleted",
                    path.display(),
                    quarantined.display()
                );
                return lbug::Database::new(path, make_config())
                    .map_err(|e| open_failure(path, e.to_string(), read_write));
            }
            if let Some(frozen) = frozen_checkpoint_already_applied(path, &msg) {
                return Err(StoreError::FrozenCheckpointAlreadyApplied(Box::new(
                    crate::error::FrozenCheckpointApplied {
                        path: path.to_path_buf(),
                        frozen,
                        detail: msg,
                    },
                )));
            }
            // nw-346 / nw-404. This is the frame that knows WHICH database
            // failed AND whether this open could be the one writing it — the
            // two facts an unreadable-WAL verdict depends on and that
            // `StoreError::from` cannot supply. See [`open_failure`].
            Err(open_failure(path, e.to_string(), read_write))
        }
    }
}

/// One additive column migration: a column a later release added to a table an
/// earlier release had already created.
///
/// Declared in ONE list rather than inline beside each `CREATE TABLE`, for the
/// two reasons the 8.0.1 upgrade regression made concrete.
///
/// First, an `ALTER TABLE` written beside the column it mirrors can end up
/// textually *before* the table exists. `Note.frontmatter_raw` did: it sat in
/// the *Repo* block, ~160 lines ahead of `CREATE NODE TABLE Note`, so on a
/// fresh database it failed with "Table Note does not exist" on every single
/// open. Applying the whole list after every `CREATE` makes that ordering
/// mistake unrepresentable.
///
/// Second, a read-only connection cannot run DDL at all, so the read path has
/// to *ask* which columns are missing before deciding whether it is worth
/// taking the writer lock. That question is only answerable against a declared
/// list — see [`GraphStore::missing_migration_columns`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ColumnMigration {
    /// Node or rel table the column belongs to. Must be created by
    /// `init_schema`; anything else can never be migrated.
    table: &'static str,
    column: &'static str,
    /// Type and default clause, e.g. `STRING DEFAULT ''`. The default is what
    /// rows written before the column existed read back as.
    type_and_default: &'static str,
}

impl ColumnMigration {
    /// `ADD IF NOT EXISTS` so an already-migrated database — the steady state,
    /// hit on every open — reports success instead of an error we would then
    /// have to pattern-match away. Verified supported by lbug 0.19.1: the
    /// grammar is `ADD SP (IF NOT EXISTS SP)? name type (DEFAULT expr)?`, and
    /// a present column returns one row reading "<table> table already has
    /// property <column>." rather than raising.
    fn ddl(&self) -> String {
        format!(
            "ALTER TABLE {} ADD IF NOT EXISTS {} {}",
            self.table, self.column, self.type_and_default
        )
    }
}

/// Every additive column migration this release knows about.
///
/// Adding a column to a `CREATE TABLE` above is only half the change: fresh
/// databases get it, upgraded ones do not. Add the matching entry here in the
/// same commit and `schema_migration_tests` covers it automatically — those
/// tests are driven by this list, so they widen as it does.
const COLUMN_MIGRATIONS: &[ColumnMigration] = &[
    // Repo display name; empty string means the row predates the column.
    ColumnMigration {
        table: "Repo",
        column: "name",
        type_and_default: "STRING DEFAULT ''",
    },
    // Repo checkout root. Empty string maps to `None` on read (see read.rs).
    ColumnMigration {
        table: "Repo",
        column: "root_path",
        type_and_default: "STRING DEFAULT ''",
    },
    // P0.1: symbol end line. Old rows stay 0 until re-indexed with `--force`.
    ColumnMigration {
        table: "Symbol",
        column: "end_line",
        type_and_default: "INT64 DEFAULT 0",
    },
    // F2.0: "framework:role" (e.g. "spring:controller"); empty for none.
    ColumnMigration {
        table: "Symbol",
        column: "framework_hint",
        type_and_default: "STRING DEFAULT ''",
    },
    // Phase 4: cross-boundary symbol matching key, from the scope chain.
    ColumnMigration {
        table: "Symbol",
        column: "canonical_id",
        type_and_default: "STRING DEFAULT ''",
    },
    // nw-291: the parser has always inferred visibility but nothing persisted
    // it, so `read.rs` rebuilt every symbol as `Inferred` and BOTH visibility
    // guards in `dead_code::infer_confidence` were unreachable. Rows written
    // before the column read back as "", which maps to `Inferred` — the honest
    // answer, and identical to 8.0.0 behaviour until `index --force`.
    ColumnMigration {
        table: "Symbol",
        column: "visibility",
        type_and_default: "STRING DEFAULT ''",
    },
    // nw-298: the raw frontmatter text, kept verbatim for round-tripping.
    ColumnMigration {
        table: "Note",
        column: "frontmatter_raw",
        type_and_default: "STRING DEFAULT ''",
    },
    // Edge evidence: the snippet that justified the edge. Empty = pre-column.
    ColumnMigration {
        table: "CALLS",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "USES",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "ACCESSES",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "IMPORTS",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "EXTENDS_SYM",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "IMPLEMENTS_SYM",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "INCLUDES_SYM",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "MEMBER_OF",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "CROSS_REPO_LINK",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    // nw-122: `display` alone cannot answer both questions a wikilink is asked.
    // For `[[Home|workspace]]` BACKLINKS wants the visible text while
    // BROKEN-LINKS wants the target; reporting the alias there rendered
    // `[[workspace]]`, a string that appears nowhere in the vault. Carry both.
    // Empty means "written before this column"; readers fall back to `display`.
    ColumnMigration {
        table: "WIKILINK_TO_NOTE",
        column: "target",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "WIKILINK_TO_HEADING",
        column: "target",
        type_and_default: "STRING DEFAULT ''",
    },
    // F11 memory-bank typed Note→Note edges.
    ColumnMigration {
        table: "SUPERSEDES",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "DEPENDS_ON",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "CAUSED_BY",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "RELATES_TO",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
    ColumnMigration {
        table: "PROJECT_INCLUDES_NOTE",
        column: "confidence",
        type_and_default: "FLOAT DEFAULT 1.0",
    },
    ColumnMigration {
        table: "IMPLEMENTS_CONTRACT",
        column: "evidence",
        type_and_default: "STRING DEFAULT ''",
    },
];

/// Does this engine error mean "the column is already there"?
///
/// `ADD IF NOT EXISTS` already reports that as success, so this is a second
/// line of defence: it keeps a normal open of an already-migrated database
/// benign even if the engine ever reports a present column as an error again.
/// Nothing else may be swallowed — the whole defect this replaces was a real
/// failure that looked exactly like a no-op.
fn is_column_already_present(message: &str) -> bool {
    message.contains("already has property") || message.contains("already exists")
}

/// The two note→code REL tables and their DDL: one definition shared by
/// schema init and [`GraphStore::truncate_references_code_edges`], so the
/// recreated tables cannot drift from the originals.
const REFERENCES_CODE_TABLES: [(&str, &str); 2] = [
    (
        "REFERENCES_CODE_NOTE_TO_SYMBOL",
        "CREATE REL TABLE IF NOT EXISTS REFERENCES_CODE_NOTE_TO_SYMBOL(\
            FROM Note TO Symbol, confidence FLOAT, source STRING)",
    ),
    (
        "REFERENCES_CODE_SECTION_TO_SYMBOL",
        "CREATE REL TABLE IF NOT EXISTS REFERENCES_CODE_SECTION_TO_SYMBOL(\
            FROM Section TO Symbol, confidence FLOAT, source STRING)",
    ),
];

impl GraphStore {
    /// Create a new persistent database at `path`, initialising schema tables.
    pub fn create(path: &Path) -> Result<Self, StoreError> {
        Self::create_inner(path, None)
    }

    /// Create a persistent database while borrowing its canonical writer
    /// authority. Crash-debris recovery is permitted only on this path.
    pub fn create_with_authority(
        path: &Path,
        authority: &DbWriteLease,
    ) -> Result<Self, StoreError> {
        Self::require_matching_authority(path, authority)?;
        Self::create_inner(path, Some(authority))
    }

    fn create_inner(path: &Path, authority: Option<&DbWriteLease>) -> Result<Self, StoreError> {
        let mut upgrade_snapshot_skip = None;
        let db = open_lbug_with_recovery(
            path,
            true,
            authority,
            hardened_system_config,
            Some(&mut upgrade_snapshot_skip),
        )?;
        let store = GraphStore {
            db: ReopenableDatabase::new(db),
            access_mode: GraphStoreAccessMode::ReadWrite,
            snapshot_replica: false,
            pagerank_cache: Mutex::new(None),
            pagerank_artifact_fingerprint: Mutex::new(None),
            pagerank_declared_parameters: Mutex::new(None),
            pagerank_generation: AtomicU64::new(0),
            pagerank_compute_lock: Mutex::new(()),
            graph_generation: AtomicU64::new(0),
            index_publication_generation_base: Mutex::new(None),
            index_publication_lease: IndexPublicationLeaseCoordinator::default(),
            interaction_cache: Mutex::new(None),
            lazy_pagerank_computes: std::sync::atomic::AtomicU64::new(0),
            git_activity_cache: Mutex::new(None),
            git_activity_weight: Mutex::new(crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT),
            db_path: Some(path.to_path_buf()),
            backing_identity: Mutex::new(backing_file_identity(path)),
            regex_ephemeral_root: None,
            regex_reader_pool: std::sync::Arc::new(Default::default()),
            ppr_graph_cache: Mutex::new(None),
            symbol_name_cache: Mutex::new(None),
            impact_snapshot_cache: Mutex::new(None),
            impact_snapshot_compute_lock: Mutex::new(()),
            embedding_index: Mutex::new(Self::load_embedding_index(path)),
            embedding_identity_error: Mutex::new(None),
            ppr_result_cache: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(128).unwrap(),
            )),
            pending_reopen: PendingReopen::default(),
            upgrade_snapshot_skip,
        };
        store.init_schema()?;
        store.ensure_publication_identity()?;
        store.load_graph_generation(&store.generation_sidecar_path());
        store.load_recorded_embedding_model_into_index();
        Ok(store)
    }

    /// Create a new persistent database with an explicitly chosen publication
    /// identity.
    ///
    /// This is the safe creation primitive for a staged full rebuild: callers
    /// derive `identity` with [`PublicationIdentity::next_publication`], so the
    /// new slot inherits the incumbent brain UUID but cannot masquerade as the
    /// incumbent publication. The destination must not already exist; this API
    /// never adopts or rewrites identity on an existing database.
    pub fn create_with_publication_identity(
        path: &Path,
        identity: &PublicationIdentity,
    ) -> Result<Self, StoreError> {
        identity.validate()?;
        if path.exists() {
            return Err(StoreError::Query(format!(
                "refusing to create staged publication over existing database {}",
                path.display()
            )));
        }
        Self::create_with_publication_identity_inner(path, identity, None)
    }

    /// Create a staged publication under an authority that atomically created
    /// the destination inode. Creation provenance prevents an arbitrary
    /// pre-existing zero-byte file from being adopted as a fresh publication.
    pub fn create_with_publication_identity_and_authority(
        path: &Path,
        identity: &PublicationIdentity,
        authority: &DbWriteLease,
    ) -> Result<Self, StoreError> {
        identity.validate()?;
        Self::require_matching_authority(path, authority)?;
        if !authority.authorizes_fresh_creation(path) {
            return Err(StoreError::Query(format!(
                "refusing to create staged publication over pre-existing database {}",
                path.display()
            )));
        }
        let size = std::fs::metadata(path)
            .map_err(|error| {
                StoreError::Query(format!(
                    "inspect freshly authorized publication database {}: {error}",
                    path.display()
                ))
            })?
            .len();
        if size != 0 {
            return Err(StoreError::Query(format!(
                "fresh publication database {} changed before initialization",
                path.display()
            )));
        }
        Self::create_with_publication_identity_inner(path, identity, Some(authority))
    }

    fn create_with_publication_identity_inner(
        path: &Path,
        identity: &PublicationIdentity,
        authority: Option<&DbWriteLease>,
    ) -> Result<Self, StoreError> {
        let mut upgrade_snapshot_skip = None;
        let db = open_lbug_with_recovery(
            path,
            true,
            authority,
            hardened_system_config,
            Some(&mut upgrade_snapshot_skip),
        )?;
        let store = GraphStore {
            db: ReopenableDatabase::new(db),
            access_mode: GraphStoreAccessMode::ReadWrite,
            snapshot_replica: false,
            pagerank_cache: Mutex::new(None),
            pagerank_artifact_fingerprint: Mutex::new(None),
            pagerank_declared_parameters: Mutex::new(None),
            pagerank_generation: AtomicU64::new(0),
            pagerank_compute_lock: Mutex::new(()),
            graph_generation: AtomicU64::new(0),
            index_publication_generation_base: Mutex::new(None),
            index_publication_lease: IndexPublicationLeaseCoordinator::default(),
            interaction_cache: Mutex::new(None),
            lazy_pagerank_computes: std::sync::atomic::AtomicU64::new(0),
            git_activity_cache: Mutex::new(None),
            git_activity_weight: Mutex::new(crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT),
            db_path: Some(path.to_path_buf()),
            backing_identity: Mutex::new(backing_file_identity(path)),
            regex_ephemeral_root: None,
            regex_reader_pool: std::sync::Arc::new(Default::default()),
            ppr_graph_cache: Mutex::new(None),
            symbol_name_cache: Mutex::new(None),
            impact_snapshot_cache: Mutex::new(None),
            impact_snapshot_compute_lock: Mutex::new(()),
            embedding_index: Mutex::new(Self::load_embedding_index(path)),
            embedding_identity_error: Mutex::new(None),
            ppr_result_cache: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(128).unwrap(),
            )),
            pending_reopen: PendingReopen::default(),
            upgrade_snapshot_skip,
        };
        store.init_schema()?;
        store.initialize_publication_identity(identity)?;
        store.load_graph_generation(&store.generation_sidecar_path());
        store.load_recorded_embedding_model_into_index();
        Ok(store)
    }

    /// Open an existing persistent database at `path`.
    /// Runs schema migrations to ensure any new tables/columns from newer
    /// versions are present (all statements are idempotent).
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_inner(path, None, None)
    }

    /// Open an existing database while borrowing its canonical writer
    /// authority. Crash-debris recovery is permitted only on this path.
    pub fn open_with_authority(path: &Path, authority: &DbWriteLease) -> Result<Self, StoreError> {
        Self::require_matching_authority(path, authority)?;
        Self::open_inner(path, Some(authority), None)
    }

    /// Open an EXISTING database that must be the publication `expected`
    /// names, under its writer authority.
    ///
    /// The identity is checked right after the engine's own crash recovery and
    /// BEFORE any NestWeaver write: no schema DDL, no column migration, no
    /// identity minted. A foreign graph copied into a publication slot (which
    /// only a writable open can read when it carries a leftover log) is refused
    /// with its identity untouched. A missing file is refused, never created.
    pub fn open_expecting_identity_with_authority(
        path: &Path,
        authority: &DbWriteLease,
        expected: &PublicationIdentity,
    ) -> Result<Self, StoreError> {
        Self::require_matching_authority(path, authority)?;
        if !matches!(path.try_exists(), Ok(true)) {
            return Err(StoreError::Query(format!(
                "the selected publication graph {} is missing; refusing to create it",
                path.display()
            )));
        }
        Self::open_inner(path, Some(authority), Some(expected))
    }

    fn open_inner(
        path: &Path,
        authority: Option<&DbWriteLease>,
        expected: Option<&PublicationIdentity>,
    ) -> Result<Self, StoreError> {
        let mut upgrade_snapshot_skip = None;
        let db = open_lbug_with_recovery(
            path,
            true,
            authority,
            hardened_system_config,
            Some(&mut upgrade_snapshot_skip),
        )?;
        if let Some(expected) = expected {
            verify_identity_before_writes(path, &db, expected)?;
        }
        let store = GraphStore {
            db: ReopenableDatabase::new(db),
            access_mode: GraphStoreAccessMode::ReadWrite,
            snapshot_replica: false,
            pagerank_cache: Mutex::new(None),
            pagerank_artifact_fingerprint: Mutex::new(None),
            pagerank_declared_parameters: Mutex::new(None),
            pagerank_generation: AtomicU64::new(0),
            pagerank_compute_lock: Mutex::new(()),
            graph_generation: AtomicU64::new(0),
            index_publication_generation_base: Mutex::new(None),
            index_publication_lease: IndexPublicationLeaseCoordinator::default(),
            interaction_cache: Mutex::new(None),
            lazy_pagerank_computes: std::sync::atomic::AtomicU64::new(0),
            git_activity_cache: Mutex::new(None),
            git_activity_weight: Mutex::new(crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT),
            db_path: Some(path.to_path_buf()),
            backing_identity: Mutex::new(backing_file_identity(path)),
            regex_ephemeral_root: None,
            regex_reader_pool: std::sync::Arc::new(Default::default()),
            ppr_graph_cache: Mutex::new(None),
            symbol_name_cache: Mutex::new(None),
            impact_snapshot_cache: Mutex::new(None),
            impact_snapshot_compute_lock: Mutex::new(()),
            embedding_index: Mutex::new(Self::load_embedding_index(path)),
            embedding_identity_error: Mutex::new(None),
            ppr_result_cache: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(128).unwrap(),
            )),
            pending_reopen: PendingReopen::default(),
            upgrade_snapshot_skip,
        };
        store.init_schema()?;
        store.ensure_publication_identity()?;
        store.load_graph_generation(&store.generation_sidecar_path());
        store.load_recorded_embedding_model_into_index();
        Ok(store)
    }

    /// Open an existing database in read-only mode. Allows concurrent access
    /// while another process (e.g. the web UI) holds the write lock.
    ///
    /// A read-only connection cannot run DDL, so this open used to skip
    /// `init_schema` entirely — and with it every column migration. That is
    /// what broke `search`, `dead-code` and `brain status` on every upgraded
    /// database in 8.0.1: the CLI read funnel (`open_store`) opens read-only,
    /// so the migrations adding `Symbol.visibility` and `Note.frontmatter_raw`
    /// never ran on the one code path that needed them. The ALTER statements
    /// themselves were always correct.
    ///
    /// So: probe the catalog read-only (cheap, no lock), and only when a column
    /// is genuinely missing take the writer lock to add it and reopen. On an
    /// up-to-date database — the steady state — this costs one catalog query
    /// per migrated table and touches no lock at all.
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        Self::open_read_only_inner(path, None)
    }

    /// Open read-only while borrowing an already-held writer authority for a
    /// schema migration, if the catalog proves one is necessary.
    pub fn open_read_only_with_authority(
        path: &Path,
        authority: &DbWriteLease,
    ) -> Result<Self, StoreError> {
        Self::require_matching_authority(path, authority)?;
        Self::open_read_only_inner(path, Some(authority))
    }

    /// Open read-only without ever attempting schema migration or crash-debris
    /// recovery. Use this for forensic probes and sealed snapshot/backup
    /// verification, where even a compatible DDL upgrade would invalidate the
    /// bytes whose identity was just checked.
    pub fn open_read_only_without_migration(path: &Path) -> Result<Self, StoreError> {
        let db = open_lbug_with_recovery(
            path,
            false,
            None,
            || bounded_system_config().read_only(true),
            None,
        )?;
        Self::finish_read_only_open(path, db)
    }

    /// Open a database an OLDER storage engine built, read-only, for the one
    /// job of replacing it.
    ///
    /// This is the narrow exemption from the engine-format refusal: it skips
    /// the marker check and every recovery arm, never runs DDL, never stamps a
    /// marker, and returns a handle whose identity reads scan `Meta` instead of
    /// using a primary-key lookup (the lookup structure is what changed). Only
    /// `publication rebuild` (reading the incumbent it rebuilds from) and
    /// `backup restore` (validating a pre-upgrade archive) call it. Any other
    /// caller should get [`StoreError::RebuildRequired`] instead.
    pub fn open_legacy_engine_read_only(path: &Path) -> Result<Self, StoreError> {
        // A log left by the OLDER engine must be finished by that engine: this
        // one would replay it (read-only opens replay in memory; a frozen log
        // or shadow refuses the open outright), and its records were written
        // with the old hash. Refused before the engine sees the file.
        if let Some(debris) = crate::engine_format::debris_present(path) {
            return Err(StoreError::Database(format!(
                "{} was built by a storage engine older than LadybugDB 0.21 and was left \
                 part-way through a write or checkpoint ({} is beside it). Open it once with \
                 the previous NestWeaver version to finish that checkpoint (start and stop its \
                 daemon), then back it up and rebuild it with this version.",
                path.display(),
                debris.display()
            )));
        }
        let _crash_guard = crate::open_crash_guard::arm(path);
        let db = lbug::Database::new(path, bounded_system_config().read_only(true))
            .map_err(|error| open_failure(path, error.to_string(), false))?;
        let mut store = Self::finish_read_only_open(path, db)?;
        store.access_mode = GraphStoreAccessMode::LegacyEngineReadOnly;
        Ok(store)
    }

    /// Open read-only, falling back to [`Self::open_legacy_engine_read_only`]
    /// ONLY when the database was refused as built by an older engine. For the
    /// rebuild and restore paths; see that function.
    pub fn open_read_only_allowing_legacy_engine(path: &Path) -> Result<Self, StoreError> {
        match Self::open_read_only_without_migration(path) {
            Err(StoreError::RebuildRequired { .. }) => Self::open_legacy_engine_read_only(path),
            other => other,
        }
    }

    /// Decide, without a writable open, whether this binary may open `path`:
    /// `Err(StoreError::RebuildRequired)` for a database an older storage
    /// engine built. The same check every constructor runs first, exposed for
    /// preflights that must refuse BEFORE spawning a process that would open
    /// it. Leaves the database and its sidecars untouched.
    pub fn check_engine_format(path: &Path) -> Result<(), StoreError> {
        if crate::engine_format::check(path)? == crate::engine_format::Precheck::NeedsProbe {
            probe_engine_format_marker(path)?;
        }
        Ok(())
    }

    /// True when this handle reads a database an older storage engine built.
    pub fn is_legacy_engine(&self) -> bool {
        self.access_mode == GraphStoreAccessMode::LegacyEngineReadOnly
    }

    /// Catalog migrations this handle still needs, rendered as
    /// `Table.column`. Strict read-only peers use this to fail with an
    /// actionable upgrade requirement instead of surfacing later binder
    /// errors or briefly becoming a writer themselves.
    pub fn missing_schema_columns(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        Ok(Self::missing_migration_columns(&conn)
            .iter()
            .map(|migration| format!("{}.{}", migration.table, migration.column))
            .collect())
    }

    fn open_read_only_inner(
        path: &Path,
        authority: Option<&DbWriteLease>,
    ) -> Result<Self, StoreError> {
        // A borrowed authority may already have survived descriptor churn in
        // an earlier phase. Restore its compatibility lock before opening any
        // new same-inode descriptor, then again after the attempt in case the
        // engine opened and closed internal descriptors or failed outright.
        Self::rearm_borrowed_authority(path, authority)?;
        let initial = open_lbug_with_recovery(
            path,
            false,
            None,
            || bounded_system_config().read_only(true),
            None,
        );
        Self::rearm_borrowed_authority(path, authority)?;
        let mut db = initial?;
        let stale = lbug::Connection::new(&db)
            .map(StoreConnection::unguarded)
            .map(|conn| {
                Self::missing_migration_columns(&conn)
                    .iter()
                    .map(|migration| format!("{}.{}", migration.table, migration.column))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !stale.is_empty() {
            drop(db);
            // Closing the probe releases every POSIX record lock this process
            // held on the database inode, including the compatibility lock on
            // a borrowed canonical authority. Re-arm before any DDL-capable
            // open, and refuse the migration if a legacy writer won the gap.
            Self::rearm_borrowed_authority(path, authority)?;
            let migration = Self::migrate_for_read_only(path, authority);
            // `migrate_for_read_only` normally restores this itself after its
            // writable handle closes. Keep this second assertion at the call
            // boundary as well so an early/error return cannot hand a caller
            // a borrowed authority whose legacy exclusion silently vanished.
            Self::rearm_borrowed_authority(path, authority)?;
            match migration {
                Ok(()) => tracing::info!(
                    "upgraded the schema of {} in place before a read-only open; \
                     added {} column(s): {}",
                    path.display(),
                    stale.len(),
                    stale.join(", ")
                ),
                Err(error) => tracing::warn!(
                    "{} is missing {} schema column(s) ({}) and could not be \
                     upgraded now ({error}); reads needing them will fail until a \
                     writer opens it",
                    path.display(),
                    stale.len(),
                    stale.join(", ")
                ),
            }
            let reopened = open_lbug_with_recovery(
                path,
                false,
                None,
                || bounded_system_config().read_only(true),
                None,
            );
            // A failed engine open closes a same-inode descriptor too. Restore
            // the borrowed authority before propagating either outcome.
            Self::rearm_borrowed_authority(path, authority)?;
            db = reopened?;
        }
        let opened = Self::finish_read_only_open(path, db);
        // A successful read-only engine open does not itself carry writer
        // authority. Reassert the compatibility lock after all constructor
        // descriptor churn so the caller's wider mutation remains protected.
        Self::rearm_borrowed_authority(path, authority)?;
        opened
    }

    fn finish_read_only_open(path: &Path, db: lbug::Database) -> Result<Self, StoreError> {
        let store = GraphStore {
            db: ReopenableDatabase::new(db),
            access_mode: GraphStoreAccessMode::ReadOnly,
            snapshot_replica: false,
            pagerank_cache: Mutex::new(None),
            pagerank_artifact_fingerprint: Mutex::new(None),
            pagerank_declared_parameters: Mutex::new(None),
            pagerank_generation: AtomicU64::new(0),
            pagerank_compute_lock: Mutex::new(()),
            graph_generation: AtomicU64::new(0),
            index_publication_generation_base: Mutex::new(None),
            index_publication_lease: IndexPublicationLeaseCoordinator::default(),
            interaction_cache: Mutex::new(None),
            lazy_pagerank_computes: std::sync::atomic::AtomicU64::new(0),
            git_activity_cache: Mutex::new(None),
            git_activity_weight: Mutex::new(crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT),
            db_path: Some(path.to_path_buf()),
            backing_identity: Mutex::new(backing_file_identity(path)),
            regex_ephemeral_root: None,
            regex_reader_pool: std::sync::Arc::new(Default::default()),
            ppr_graph_cache: Mutex::new(None),
            symbol_name_cache: Mutex::new(None),
            impact_snapshot_cache: Mutex::new(None),
            impact_snapshot_compute_lock: Mutex::new(()),
            embedding_index: Mutex::new(Self::load_embedding_index(path)),
            embedding_identity_error: Mutex::new(None),
            ppr_result_cache: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(128).unwrap(),
            )),
            pending_reopen: PendingReopen::default(),
            upgrade_snapshot_skip: None,
        };
        store.load_graph_generation(&store.generation_sidecar_path());
        store.load_recorded_embedding_model_into_index();
        Ok(store)
    }

    /// Open an existing database if it exists, or create a new one with schema initialised.
    pub fn open_or_create(path: &Path) -> Result<Self, StoreError> {
        if path.exists() {
            Self::open(path)
        } else {
            Self::create(path)
        }
    }

    /// Open or create a database while borrowing its canonical writer
    /// authority. Crash-debris recovery is permitted only on this path.
    pub fn open_or_create_with_authority(
        path: &Path,
        authority: &DbWriteLease,
    ) -> Result<Self, StoreError> {
        Self::require_matching_authority(path, authority)?;
        if path.exists() {
            Self::open_inner(path, Some(authority), None)
        } else {
            Self::create_inner(path, Some(authority))
        }
    }

    /// Try to open the database read-write; if the write lock is already held
    /// by another process (e.g. the file-watcher), fall back to read-only.
    ///
    /// MCP servers and other read-heavy consumers should call this instead of
    /// `open_or_create` so they can coexist with a running watcher.
    pub fn open_or_readonly(path: &Path) -> Result<Self, StoreError> {
        match Self::open_or_create(path) {
            Ok(store) => Ok(store),
            Err(_) => {
                tracing::info!(
                    "database is locked by another process, opening read-only: {}",
                    path.display()
                );
                Self::open_read_only(path)
            }
        }
    }

    /// Create an in-memory database and initialise schema tables.
    pub fn in_memory() -> Result<Self, StoreError> {
        let db = lbug::Database::in_memory(bounded_system_config())?;
        let regex_ephemeral_root = tempfile::Builder::new()
            .prefix("nestweaver-regex-v3-memory-")
            .tempdir()
            .map_err(|error| StoreError::Query(format!("create in-memory regex root: {error}")))?;
        let store = GraphStore {
            db: ReopenableDatabase::new(db),
            access_mode: GraphStoreAccessMode::ReadWrite,
            snapshot_replica: false,
            pagerank_cache: Mutex::new(None),
            pagerank_artifact_fingerprint: Mutex::new(None),
            pagerank_declared_parameters: Mutex::new(None),
            pagerank_generation: AtomicU64::new(0),
            pagerank_compute_lock: Mutex::new(()),
            graph_generation: AtomicU64::new(0),
            index_publication_generation_base: Mutex::new(None),
            index_publication_lease: IndexPublicationLeaseCoordinator::default(),
            interaction_cache: Mutex::new(None),
            lazy_pagerank_computes: std::sync::atomic::AtomicU64::new(0),
            git_activity_cache: Mutex::new(None),
            git_activity_weight: Mutex::new(crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT),
            db_path: None,
            backing_identity: Mutex::new(None),
            regex_ephemeral_root: Some(regex_ephemeral_root),
            regex_reader_pool: std::sync::Arc::new(Default::default()),
            ppr_graph_cache: Mutex::new(None),
            symbol_name_cache: Mutex::new(None),
            impact_snapshot_cache: Mutex::new(None),
            impact_snapshot_compute_lock: Mutex::new(()),
            embedding_index: Mutex::new(crate::search::EmbeddingIndex::new()),
            embedding_identity_error: Mutex::new(None),
            ppr_result_cache: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(128).unwrap(),
            )),
            pending_reopen: PendingReopen::default(),
            upgrade_snapshot_skip: None,
        };
        store.init_schema()?;
        store.ensure_publication_identity()?;
        store.load_recorded_embedding_model_into_index();
        Ok(store)
    }

    /// Current PageRank cache generation. Starts at 0; bumps once per
    /// successful `compute_pagerank` call. Stable across `open` reopens
    /// only after the in-memory cache is reloaded from the sidecar.
    pub fn pagerank_generation(&self) -> u64 {
        self.pagerank_generation.load(Ordering::Acquire)
    }

    /// Access capability derived from the constructor; callers cannot upgrade
    /// a read-only handle with a boolean argument.
    pub fn access_mode(&self) -> GraphStoreAccessMode {
        self.access_mode
    }

    /// Mark this handle as the store of a read-only snapshot replica. Called
    /// once, right after the daemon opens the replica's store; every other
    /// open path, `open_read_only` included, leaves it unset.
    #[must_use]
    pub fn into_snapshot_replica(mut self) -> Self {
        self.snapshot_replica = true;
        self
    }

    /// True when this handle serves a read-only snapshot replica, which must
    /// not write derived cache files (clusters, summary, PageRank sidecars).
    pub fn is_snapshot_replica(&self) -> bool {
        self.snapshot_replica
    }

    pub fn is_read_write(&self) -> bool {
        self.access_mode == GraphStoreAccessMode::ReadWrite
    }

    /// True if the caller's observed generation is older than the current
    /// one, meaning PageRank scores have changed since the caller last
    /// consulted them.
    pub fn is_pagerank_stale(&self, observed: u64) -> bool {
        observed < self.pagerank_generation()
    }

    /// nw-055 (P1b): drop the in-memory PageRank score cache so the next rank
    /// query recomputes fresh.
    ///
    /// The `pagerank_cache` score map is NOT generation-keyed, so bumping the
    /// graph generation after a deletion (which invalidates the
    /// generation-keyed `symbol_name_cache` / `ppr_graph_cache`) does NOT
    /// refresh these scores — a rank query after a code-repo removal would
    /// keep serving scores computed over the pre-deletion graph (surviving
    /// nodes' scores still reflecting the removed nodes' edges). Delete RPCs
    /// that remove CODE repos (`remove_repo`, `prune_stale`) call this so the
    /// next `ensure_pagerank_loaded` recomputes via the nw-029 single-flight.
    /// Lazy (recompute on next rank query) rather than eager, matching nw-029.
    pub fn invalidate_pagerank(&self) {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.invalidate_ranking_caches_locked();
    }

    /// Dirty-read refusals must not destroy the active publisher's freshly
    /// computed scores in its compute-to-save gap. Establishment and retirement
    /// barriers own cache invalidation for a reserved in-process publication.
    /// An unreserved lease (e.g. snapshot work), abandoned owner, or external
    /// publication provides no such protection and retains fail-closed eviction.
    /// The caller must hold `pagerank_compute_lock`; query refusal is unchanged.
    pub(crate) fn invalidate_unowned_ranking_caches_locked(&self) {
        let reservation_owned = {
            let state = self
                .index_publication_lease
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.owner.is_some() && state.reservation_owner == state.owner
        };
        let publication_owned = reservation_owned
            && self
                .index_publication_generation_base
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_some();
        if !publication_owned {
            self.invalidate_ranking_caches_locked();
        }
    }

    pub(crate) fn invalidate_ranking_caches_locked(&self) {
        *self
            .pagerank_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .pagerank_artifact_fingerprint
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .ppr_graph_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.ppr_result_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .symbol_name_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .impact_snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Whether the live PageRank cache holds CODE-ONLY scores: Symbol nodes
    /// and code edges, whatever damping and iterations produced them. The
    /// caller must hold `pagerank_compute_lock`.
    fn cached_pagerank_is_code_only_locked(&self) -> bool {
        if self
            .pagerank_cache
            .lock()
            .map(|cache| cache.is_none())
            .unwrap_or(true)
        {
            return false;
        }
        let declared = self
            .pagerank_declared_parameters
            .lock()
            .ok()
            .and_then(|params| params.clone());
        let Some(declared) = declared else {
            return false;
        };
        let code_only = crate::ranking::pagerank_declared_parameters(
            crate::ranking::PAGERANK_DAMPING,
            crate::ranking::PAGERANK_ITERATIONS,
            &crate::ranking::GraphScope::code_only(),
        );
        declared.get("node_queries") == code_only.get("node_queries")
            && declared.get("edge_queries") == code_only.get("edge_queries")
    }

    /// [`Self::invalidate_ranking_caches_locked`] for a publication that
    /// changes no Symbol node and no code edge (D1: note->code links, project
    /// note memberships). Code-only PageRank cannot see such a change, so a
    /// code-only cache survives it; every other ranking cache is discarded.
    /// Returns whether the PageRank cache was kept.
    fn invalidate_ranking_caches_for_non_code_change_locked(&self) -> bool {
        if !self.cached_pagerank_is_code_only_locked() {
            self.invalidate_ranking_caches_locked();
            return false;
        }
        *self
            .ppr_graph_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.ppr_result_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .symbol_name_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .impact_snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        true
    }

    /// [`Self::invalidate_pagerank`] for a committed change to no Symbol node
    /// and no code edge. Returns whether a code-only PageRank cache was kept.
    pub fn invalidate_ranking_for_non_code_change(&self) -> bool {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.invalidate_ranking_caches_for_non_code_change_locked()
    }

    /// [`Self::with_index_publication_rank_barrier`] for a publication that
    /// changes no Symbol node and no code edge: a code-only PageRank cache
    /// survives it (D1).
    pub fn with_non_code_publication_rank_barrier<T>(&self, operation: impl FnOnce() -> T) -> T {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = operation();
        self.invalidate_ranking_caches_for_non_code_change_locked();
        result
    }

    /// Run a publication marker transition while excluding PageRank readers,
    /// computations, and generation-keyed cache publication, then discard
    /// caches before releasing them. Establishment and retirement both use
    /// this barrier so no dirty-window state can survive publication.
    pub fn with_index_publication_rank_barrier<T>(&self, operation: impl FnOnce() -> T) -> T {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = operation();
        self.invalidate_ranking_caches_locked();
        result
    }

    /// Test hook (D2): observe every write a connection on this database
    /// starts — an explicit `BEGIN TRANSACTION` or a non-read-only prepared
    /// statement — so a test can prove none happens outside its write gate.
    /// Raw auto-commit writes sent through `query()` are not classified.
    #[doc(hidden)]
    pub fn set_write_observer(&self, observer: Option<crate::WriteObserver>) {
        self.db.native_admission.set_write_observer(observer);
    }

    /// Load pre-computed interaction memory scores into the in-memory cache.
    /// When present, PPR slightly boosts nodes the walk already reached in
    /// proportion to these scores (never nodes it did not reach).
    pub fn load_interaction_cache(&self, scores: HashMap<String, f64>) {
        *self
            .interaction_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(scores);
    }

    /// Clear the interaction memory cache (disables the PPR bias).
    pub fn clear_interaction_cache(&self) {
        *self
            .interaction_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Feature F12: load pre-computed git-activity recency scores
    /// (`path -> score ∈ [0, 1]`) into the in-memory cache. When present,
    /// `pagerank_score` is multiplied at read time by a clamped recency factor
    /// (see [`git_activity_multiplier`]). Passing an empty map is equivalent to
    /// not loading at all (every file → neutral).
    pub fn load_git_activity_cache(&self, scores: HashMap<String, HashMap<String, f64>>) {
        *self
            .git_activity_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(scores);
    }

    /// Clear the git-activity recency cache (restores neutral ranking).
    /// Invalidate exactly one removed repository without disturbing other rankings.
    pub fn clear_repo_git_activity(&self, repo_uid: &str) {
        let mut cache = self
            .git_activity_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(scores) = cache.as_mut() {
            scores.remove(repo_uid);
        }
    }

    pub fn clear_git_activity_cache(&self) {
        *self
            .git_activity_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Load the git-activity sidecar (`path -> score` JSON) from `path` into the
    /// in-memory cache. No-op when the file is absent or corrupt (neutral path).
    pub fn load_git_activity_sidecar(&self, path: &Path) -> Result<(), StoreError> {
        if path.exists() {
            let json = std::fs::read_to_string(path)
                .map_err(|e| StoreError::Query(format!("read: {e}")))?;
            // Version-checked and repo-keyed. A v1 flat map fails this parse
            // and is treated as absent, which is neutral rather than wrong.
            //
            // nw-258(b). The version check is now PERFORMED, not merely
            // claimed. This comment asserted it for a loader that never read
            // `sidecar.version`, while the engine-side loader
            // (`git_activity::load_git_activity_sidecar`) — used by the writer
            // and the delete path, and by NO query route — did check it. So the
            // guard `a_newer_version_is_discarded_rather_than_misread` pinned a
            // property that all three RANKING paths lacked: this loader, the
            // daemon's (`server.rs`), the MCP wrapper's and the CLI's.
            //
            // A shape check is not a version check. A v1 flat map fails the
            // parse, but a v3 that keeps the shape and changes the SEMANTICS
            // would have loaded silently and mis-ranked.
            let sidecar: crate::git_activity_sidecar::GitActivitySidecar =
                match serde_json::from_str(&json) {
                    Ok(sidecar) => sidecar,
                    Err(error) => {
                        tracing::debug!(
                            path = %path.display(),
                            error = %error,
                            "git-activity sidecar corrupt or legacy v1 flat format; ignoring"
                        );
                        return Ok(());
                    }
                };
            if sidecar.version != crate::git_activity_sidecar::GITACTIVITY_VERSION {
                tracing::debug!(
                    path = %path.display(),
                    found_version = sidecar.version,
                    expected_version = crate::git_activity_sidecar::GITACTIVITY_VERSION,
                    "git-activity sidecar version mismatch; discarding (re-index to restore)"
                );
                return Ok(());
            }
            self.load_git_activity_cache(sidecar.repos);
        }
        Ok(())
    }

    /// Return the git-activity recency score for a file, or `None` when none is
    /// loaded for it (→ neutral multiplier of exactly 1.0).
    ///
    /// Keyed by repo FIRST. `path` is repo-relative, so without the repo uid
    /// two repos sharing `src/main.rs` returned each other's recency.
    pub fn git_activity_score(&self, repo_uid: &str, path: &str) -> Option<f64> {
        self.git_activity_cache.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|repos| repos.get(repo_uid))
                .and_then(|paths| paths.get(path).copied())
        })
    }

    /// True when git-activity recency scores are loaded (Feature F12 active).
    pub fn has_git_activity(&self) -> bool {
        self.git_activity_cache
            .lock()
            .ok()
            .map(|g| g.as_ref().is_some_and(|m| !m.is_empty()))
            .unwrap_or(false)
    }

    /// Override the git-activity recency weight (from `[ranking] git_activity_weight`).
    pub fn set_git_activity_weight(&self, weight: f64) {
        *self
            .git_activity_weight
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = weight;
    }

    /// The currently-configured git-activity recency weight.
    pub fn git_activity_weight(&self) -> f64 {
        self.git_activity_weight
            .lock()
            .map(|g| *g)
            .unwrap_or(crate::ranking::DEFAULT_GIT_ACTIVITY_WEIGHT)
    }

    /// Internal: bump the generation counter. Called by `compute_pagerank`
    /// after a successful re-rank.
    pub(crate) fn bump_pagerank_generation(&self) {
        self.pagerank_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Current graph data generation. Starts at 0; bumps once per successful
    /// watcher batch that modifies the graph (nodes or edges added/removed).
    /// Lets the web UI and other consumers detect staleness without diffing
    /// the full graph.
    pub fn graph_generation(&self) -> u64 {
        self.graph_generation.load(Ordering::Acquire)
    }

    /// Bump the graph generation counter. Called by watchers after each batch
    /// that modifies the graph. The web server can poll this to detect when to
    /// push an SSE event to connected clients.
    pub fn bump_graph_generation(&self) {
        if let Err(error) = self.try_bump_graph_generation() {
            tracing::error!(%error, "refusing to wrap exhausted graph generation");
        }
    }

    /// Advance the live generation without ever wrapping to a reused value.
    ///
    /// This is the UNGATED administrative bump (the delete/merge finalize path
    /// calls it without holding the publication lease). If a dirty reservation is
    /// present it means either a live publication is mid-flight (lease held → fail
    /// closed, never clobber it) OR a prior publisher crashed leaving an abandoned
    /// reservation (lease unowned → RECOVER, rather than wedging every future admin
    /// bump for the daemon's lifetime — nw-091 / Bug 3A). The old code always
    /// failed closed, so one dropped lease permanently broke remove_vault /
    /// merge_instance / prune_stale.
    pub fn try_bump_graph_generation(&self) -> Result<u64, StoreError> {
        {
            let mut reservation = self
                .index_publication_generation_base
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(canonical) = *reservation {
                // Probe ownership WHILE holding `base`. Lock order base → lease is
                // safe: no path holds both (reserve drops the lease guard before
                // locking base; acquire never touches base), so this cannot
                // deadlock, and probing under the base lock closes the TOCTOU.
                if self.index_publication_lease_is_unowned() {
                    // Abandoned reservation from a crashed publisher: roll the
                    // dirty N+1 back to the last clean generation and clear it (the
                    // N+1 was never durably published as canonical, so reusing it is
                    // safe — mirrors cancel_index_publication_generation), then bump.
                    self.graph_generation.store(canonical, Ordering::Release);
                    *reservation = None;
                } else {
                    return Err(StoreError::Query(
                        "index publication generation is already reserved".to_string(),
                    ));
                }
            }
        }
        // `fetch_update` is deprecated in favour of `try_update` from Rust
        // 1.99, which older supported toolchains do not have.
        #[allow(deprecated)]
        let previous =
            self.graph_generation
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    current.checked_add(1)
                });
        previous
            .map(|previous| previous + 1)
            .map_err(|_| StoreError::Query("graph generation exhausted".to_string()))
    }

    /// Wait for exclusive ownership of a complete index publication lifetime.
    ///
    /// Acquisition is blocking and intended for the engine's synchronous
    /// indexing and watcher paths. The returned lease is `Send` and holds no
    /// mutex guard, so moving the synchronous work to a blocking worker thread
    /// remains safe.
    pub fn acquire_index_publication_lease(&self) -> Result<IndexPublicationLease<'_>, StoreError> {
        // Every graph publisher (index, watcher batch, vault refresh) comes
        // through here before its first write.
        self.verify_backing_file()?;
        let mut state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let wait_started = std::time::Instant::now();
        let mut next_report = std::time::Duration::from_secs(30);
        let mut registered_waiter = false;
        while state.owner.is_some() {
            if !registered_waiter {
                state.waiters = state.waiters.checked_add(1).ok_or_else(|| {
                    StoreError::Query("index publication waiter count exhausted".into())
                })?;
                registered_waiter = true;
                self.index_publication_lease.available.notify_all();
            }
            let (next, _timeout) = self
                .index_publication_lease
                .available
                .wait_timeout(state, next_report.saturating_sub(wait_started.elapsed()))
                .unwrap_or_else(|error| error.into_inner());
            state = next;
            if Self::wait_report_due(wait_started.elapsed(), &mut next_report)
                && state.owner.is_some()
            {
                tracing::warn!(owner_token = ?state.owner, owner = ?state.owner_label,
                    owner_age_secs = state.owner_since.map(|since| since.elapsed().as_secs()),
                    waiters = state.waiters, waited_secs = wait_started.elapsed().as_secs(),
                    "still waiting for index publication ownership");
            }
        }
        if registered_waiter {
            state.waiters -= 1;
        }
        // The file may have disappeared while this publisher was queued.
        // Check at admission, before assigning ownership or allowing writes.
        self.verify_backing_file()?;
        let token = state.next_token;
        state.next_token = token.checked_add(1).ok_or_else(|| {
            StoreError::Query("index publication ownership token exhausted".into())
        })?;
        state.owner = Some(token);
        state.owner_label = Some(
            std::thread::current()
                .name()
                .unwrap_or("publisher")
                .to_string(),
        );
        state.owner_since = Some(std::time::Instant::now());
        state.revision = state.revision.wrapping_add(1);
        Ok(IndexPublicationLease {
            store: self,
            token,
            reservation: Cell::new(IndexPublicationReservationState::Unreserved),
            released: false,
        })
    }

    /// Acquire the publication lease only if it is free right now.
    ///
    /// [`Self::acquire_index_publication_lease`] blocks, which is correct for a
    /// publisher that must run. Abandoned-publication recovery is opportunistic:
    /// if a live in-process publisher already owns the lease then the
    /// publication is by definition not abandoned, and recovery must decline
    /// rather than queue behind it.
    pub fn try_acquire_index_publication_lease(
        &self,
    ) -> Result<Option<IndexPublicationLease<'_>>, StoreError> {
        let mut state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner.is_some() {
            return Ok(None);
        }
        self.verify_backing_file()?;
        let token = state.next_token;
        state.next_token = token.checked_add(1).ok_or_else(|| {
            StoreError::Query("index publication ownership token exhausted".into())
        })?;
        state.owner = Some(token);
        state.owner_label = Some(
            std::thread::current()
                .name()
                .unwrap_or("publisher")
                .to_string(),
        );
        state.owner_since = Some(std::time::Instant::now());
        state.revision = state.revision.wrapping_add(1);
        Ok(Some(IndexPublicationLease {
            store: self,
            token,
            reservation: Cell::new(IndexPublicationReservationState::Unreserved),
            released: false,
        }))
    }

    /// Current number of publishers or snapshot readers waiting for ownership.
    #[doc(hidden)]
    pub fn index_publication_waiter_count(&self) -> usize {
        self.index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .waiters
    }

    /// Wait until at least `minimum` publication owners are registered as blocked.
    #[doc(hidden)]
    pub fn wait_for_index_publication_waiters(
        &self,
        minimum: usize,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while state.waiters < minimum {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, timed) = self
                .index_publication_lease
                .available
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
            state = next;
            if timed.timed_out() && state.waiters < minimum {
                return false;
            }
        }
        true
    }

    fn record_index_publication_reservation_owner(&self, token: u64) -> Result<(), StoreError> {
        let mut state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner != Some(token) {
            return Err(StoreError::Query(
                "index publication reservation is not owned by this token".into(),
            ));
        }
        state.reservation_owner = Some(token);
        Ok(())
    }

    fn validate_index_publication_owner(&self, token: u64) -> Result<(), StoreError> {
        let state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner == Some(token) {
            Ok(())
        } else {
            Err(StoreError::Query(
                "index publication lease is not owned by this token".into(),
            ))
        }
    }

    /// Deterministic cadence shared by unbounded waits. Callers supply
    /// elapsed time so boundary behavior can be tested without sleeping.
    #[doc(hidden)]
    pub fn wait_report_due(elapsed: std::time::Duration, next: &mut std::time::Duration) -> bool {
        if elapsed < *next {
            return false;
        }
        *next = elapsed.saturating_add(std::time::Duration::from_secs(30));
        true
    }

    /// Snapshot changes on acquisition AND release, including a watcher that
    /// was already active before an off-gate scan began.
    pub fn index_publication_revision(&self) -> u64 {
        self.index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    pub fn index_publication_owner_snapshot(&self) -> Option<(u64, String, u64)> {
        let state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some((
            state.owner?,
            state.owner_label.clone().unwrap_or_default(),
            state.owner_since?.elapsed().as_secs(),
        ))
    }

    /// True when no in-process owner currently holds the index-publication lease.
    ///
    /// A leftover `index_publication_generation_base` while the lease is UNOWNED
    /// is an abandoned reservation from a prior owner that dropped its lease
    /// without completing (e.g. the daemon crashed mid-publish) — safe to recover.
    /// While a lease IS held, a live publication is mid-flight and the reservation
    /// must stay fail-closed. This is the live-vs-dead signal the admin path keys
    /// on so a crash can't wedge every future generation bump forever (nw-091).
    pub fn index_publication_lease_is_unowned(&self) -> bool {
        self.index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .owner
            .is_none()
    }

    /// Block until no in-process publisher owns the lease. Does not take it.
    ///
    /// Write-gate holders that must acquire publication next call this after
    /// dropping the write gate so a publisher that already owns the lease
    /// (and needs the write gate to finalize) can finish. Taking the lease
    /// here would invert the lock order: write-then-publication is required.
    /// Registers as a waiter so [`Self::wait_for_index_publication_waiters`]
    /// can observe the yield.
    pub fn wait_until_index_publication_unowned(&self) {
        self.wait_until_index_publication_unowned_inner(None);
    }

    /// [`Self::wait_until_index_publication_unowned`] that gives up when
    /// `abort()` turns true (nw-1018). Returns `true` once publication is
    /// unowned and `false` when aborted first; the waiter registration is
    /// undone on both exits. `abort` is polled in short slices because the
    /// thread that sets it does not signal the lease's condition variable.
    ///
    /// `abort` runs while the lease's state mutex is held, so it must be
    /// cheap and must not take any store or lease lock (an atomic load is
    /// the intended shape).
    pub fn wait_until_index_publication_unowned_or(&self, abort: &dyn Fn() -> bool) -> bool {
        self.wait_until_index_publication_unowned_inner(Some(abort))
    }

    /// How long one condition-variable wait may last. Only a waiter that can
    /// be cancelled needs the short slice; the others sleep until the next
    /// progress report is due.
    fn publication_wait_slice(
        has_abort: bool,
        until_report: std::time::Duration,
    ) -> std::time::Duration {
        if has_abort {
            until_report.min(std::time::Duration::from_millis(50))
        } else {
            until_report
        }
    }

    fn wait_until_index_publication_unowned_inner(&self, abort: Option<&dyn Fn() -> bool>) -> bool {
        let mut state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner.is_none() {
            return true;
        }
        let wait_started = std::time::Instant::now();
        let mut next_report = std::time::Duration::from_secs(30);
        let mut registered_waiter = false;
        if let Some(count) = state.waiters.checked_add(1) {
            state.waiters = count;
            registered_waiter = true;
            self.index_publication_lease.available.notify_all();
        }
        let mut aborted = false;
        while state.owner.is_some() {
            if abort.is_some_and(|abort| abort()) {
                aborted = true;
                break;
            }
            let (next, _timeout) = self
                .index_publication_lease
                .available
                .wait_timeout(
                    state,
                    Self::publication_wait_slice(
                        abort.is_some(),
                        next_report.saturating_sub(wait_started.elapsed()),
                    ),
                )
                .unwrap_or_else(|error| error.into_inner());
            state = next;
            if Self::wait_report_due(wait_started.elapsed(), &mut next_report)
                && state.owner.is_some()
            {
                tracing::warn!(owner_token = ?state.owner, owner = ?state.owner_label,
                    owner_age_secs = state.owner_since.map(|since| since.elapsed().as_secs()),
                    waiters = state.waiters, waited_secs = wait_started.elapsed().as_secs(),
                    "still waiting for index publication ownership");
            }
        }
        if registered_waiter {
            state.waiters -= 1;
        }
        !aborted
    }

    fn release_index_publication_lease(&self, token: u64) -> Result<(), StoreError> {
        let mut state = self
            .index_publication_lease
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner != Some(token) {
            return Err(StoreError::Query(
                "index publication lease release attempted by a non-owner".into(),
            ));
        }
        state.owner = None;
        state.owner_label = None;
        state.owner_since = None;
        state.revision = state.revision.wrapping_add(1);
        state.reservation_owner = None;
        drop(state);
        self.index_publication_lease.available.notify_all();
        Ok(())
    }

    /// Verify that both the dirty reservation and its distinct clean
    /// publication generation are available.
    fn preflight_index_publication_generation(&self, token: u64) -> Result<(), StoreError> {
        self.validate_index_publication_owner(token)?;
        let base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let canonical = (*base).unwrap_or_else(|| self.graph_generation());
        canonical.checked_add(2).map(|_| ()).ok_or_else(|| {
            StoreError::Query("graph generation exhausted during index publication".into())
        })
    }

    /// Verify that an in-memory publication can advance once after its graph
    /// mutation. Unlike a persistent publication, no dirty N+1 is exposed and
    /// no distinct clean N+2 is required.
    fn preflight_transient_index_publication_generation(
        &self,
        token: u64,
    ) -> Result<(), StoreError> {
        self.validate_index_publication_owner(token)?;
        let mut base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Reaching here means THIS caller holds the exclusive lease (validated
        // above), so no concurrent live publisher exists — a leftover reservation
        // is abandoned by a prior owner that dropped its lease (crash). Recover it
        // (restore canonical) instead of failing closed forever (nw-091 / Bug 3A),
        // matching the persistent reserve path's recovery.
        if let Some(canonical) = base.take() {
            self.graph_generation.store(canonical, Ordering::Release);
        }
        drop(base);
        self.graph_generation()
            .checked_add(1)
            .map(|_| ())
            .ok_or_else(|| {
                StoreError::Query("graph generation exhausted during index publication".into())
            })
    }

    /// Reserve the dirty generation for an in-progress publication. Repeated
    /// calls during the same dirty recovery return the same N+1 value. The
    /// clean N+2 successor is preflighted before changing live state.
    fn reserve_index_publication_generation(
        &self,
        token: u64,
    ) -> Result<IndexPublicationGenerationReservation, StoreError> {
        self.validate_index_publication_owner(token)?;
        let mut base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(canonical) = *base {
            canonical.checked_add(2).ok_or_else(|| {
                StoreError::Query("graph generation exhausted during index publication".into())
            })?;
            let generation = canonical.checked_add(1).ok_or_else(|| {
                StoreError::Query("graph generation exhausted during index publication".into())
            })?;
            return Ok(IndexPublicationGenerationReservation {
                generation,
                recovered: true,
            });
        }

        let canonical = self.graph_generation();
        canonical.checked_add(2).ok_or_else(|| {
            StoreError::Query("graph generation exhausted during index publication".into())
        })?;
        let reserved = canonical.checked_add(1).ok_or_else(|| {
            StoreError::Query("graph generation exhausted during index publication".into())
        })?;
        *base = Some(canonical);
        self.graph_generation.store(reserved, Ordering::Release);
        Ok(IndexPublicationGenerationReservation {
            generation: reserved,
            recovered: false,
        })
    }

    /// Re-derive a fail-closed publication base whose successors are
    /// unavailable, so an interrupted publication can be completed at all.
    ///
    /// When `.generation` is missing or unparseable *while* the marker is
    /// present, `load_fail_closed_index_publication_generation` takes
    /// `canonical = u64::MAX` — deliberately, so nothing can complete a
    /// publication on top of an unknown canonical value. The cost is that
    /// `checked_add(2)` then overflows in every preflight and reserve path, so
    /// the publication can never complete and the user sees a *different*
    /// error (`graph generation exhausted during index publication`) rather
    /// than the dirty-publication one. Recovery that ignored this arm would
    /// appear to fix nothing.
    ///
    /// The fix is to re-derive rather than to add to `MAX`. The note that
    /// specified this work says "re-derive from the database"; there is no
    /// generation column in the database — the counter's only durable home is
    /// the `<db>.generation` sidecar — so re-derivation re-reads that sidecar
    /// and, when it is still unreadable, falls back to `0`. `0` is not a new
    /// risk: it is exactly what a *clean* open of a store with no `.generation`
    /// sidecar already uses (`load_graph_generation` leaves the freshly-opened
    /// `AtomicU64::new(0)` untouched), so recovery lands on the same canonical
    /// value the clean path would have.
    ///
    /// Returns the canonical base in force after the call, or `None` when the
    /// base did not need re-deriving.
    fn rederive_unavailable_index_publication_base(
        &self,
        token: u64,
        generation_path: &Path,
    ) -> Result<Option<u64>, StoreError> {
        self.validate_index_publication_owner(token)?;
        let mut base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(canonical) = *base else {
            return Ok(None);
        };
        if canonical.checked_add(2).is_some() {
            return Ok(None);
        }
        let rederived = std::fs::read_to_string(generation_path)
            .ok()
            .and_then(|contents| contents.trim().parse::<u64>().ok())
            .filter(|value| value.checked_add(2).is_some())
            .unwrap_or(0);
        *base = Some(rederived);
        self.graph_generation
            .store(rederived.saturating_add(1), Ordering::Release);
        Ok(Some(rederived))
    }

    /// Confirm that a lease acquired for backup/snapshot work did not inherit
    /// an abandoned or active publication. Holding the lease makes this check
    /// stable until the reader releases it.
    fn ensure_clean_index_publication_for_snapshot(&self, token: u64) -> Result<(), StoreError> {
        self.validate_index_publication_owner(token)?;
        let reserved = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some();
        if reserved || self.is_index_publication_dirty() {
            return Err(StoreError::Query(
                "dirty index publication prevents a consistent snapshot".into(),
            ));
        }
        Ok(())
    }

    /// Return the distinct N+2 generation to persist for an active dirty
    /// publication without exposing it to live cache consumers yet.
    fn clean_index_publication_generation(&self, token: u64) -> Result<u64, StoreError> {
        self.validate_index_publication_owner(token)?;
        let base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let canonical = base.ok_or_else(|| {
            StoreError::Query("index publication generation is not reserved".into())
        })?;
        canonical.checked_add(2).ok_or_else(|| {
            StoreError::Query("graph generation exhausted during index publication".into())
        })
    }

    /// Make the prepared N+2 generation live immediately before retiring the
    /// dirty marker. Callers must hold the publication rank barrier.
    fn publish_clean_index_publication_generation(&self, token: u64) -> Result<u64, StoreError> {
        let clean = self.clean_index_publication_generation(token)?;
        self.graph_generation.store(clean, Ordering::Release);
        Ok(clean)
    }

    /// A marker-retirement failure may have briefly exposed the persisted
    /// clean value. Treat it as the next canonical base and reserve a newer
    /// dirty value so that generation can never be reused on retry.
    fn fail_clean_index_publication_generation(&self, token: u64) -> Result<(), StoreError> {
        self.validate_index_publication_owner(token)?;
        let mut base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(canonical) = *base
            && let Some(clean) = canonical.checked_add(2)
        {
            *base = Some(clean);
            self.graph_generation
                .store(clean.saturating_add(1), Ordering::Release);
        }
        Ok(())
    }

    /// Mark a durably published reserved generation as canonical.
    fn complete_index_publication_generation(&self, token: u64) -> Result<(), StoreError> {
        self.validate_index_publication_owner(token)?;
        *self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        Ok(())
    }

    /// Restore the canonical generation when a marker was established but no
    /// graph mutation was attempted.
    fn cancel_index_publication_generation(&self, token: u64) -> Result<(), StoreError> {
        self.validate_index_publication_owner(token)?;
        let mut base = self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(canonical) = base.take() {
            self.graph_generation.store(canonical, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) fn clear_index_publication_generation_on_clean_load(&self) {
        *self
            .index_publication_generation_base
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// The on-disk database path this store was opened from, when known
    /// (`None` for in-memory stores). Lets callers locate sidecars.
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Refuse to write when the database file this handle opened is no longer
    /// the file at its path: deleted (`rm`, `rm -rf` of its directory) or
    /// replaced (a restore, a copy over it). Writes through the open handle
    /// would land in an orphaned inode, be reported as successful, and vanish
    /// when the process exits. In-memory stores, and platforms without inode
    /// identity, always pass.
    pub fn verify_backing_file(&self) -> Result<(), StoreError> {
        let (Some(path), Some(opened)) = (
            self.db_path.as_deref(),
            *self
                .backing_identity
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        ) else {
            return Ok(());
        };
        match backing_file_identity(path) {
            Some(current) if current == opened => Ok(()),
            Some(_) => Err(StoreError::Database(format!(
                "database file {} was replaced while this process held the previous one open; \
                 refusing to write to the orphaned copy. Restart the daemon to open the current \
                 file",
                path.display()
            ))),
            None => Err(StoreError::Database(format!(
                "database file {} was deleted while this process held it open; refusing to \
                 write to the orphaned copy, which would be lost at exit. Restart the daemon \
                 (and re-index) to recreate it",
                path.display()
            ))),
        }
    }

    /// Whether an indexing writer durably marked graph publication incomplete.
    /// While this marker exists, or its state cannot be determined, canonical
    /// generation and PageRank sidecars may predate the committed graph and
    /// must not be treated as authoritative.
    pub fn is_index_publication_dirty(&self) -> bool {
        self.db_path.as_ref().is_some_and(|path| {
            Self::index_publication_marker_for(path)
                .try_exists()
                .unwrap_or(true)
        })
    }

    /// Whether the PageRank/PPR ranking gate specifically must refuse
    /// (nw-475, Task 5.2, owner decision Q7). Same predicate as
    /// [`is_index_publication_dirty`](Self::is_index_publication_dirty)
    /// EXCEPT for one exception: a *young* marker whose recorded `reason`
    /// is exactly
    /// [`crate::index_publication::MARKER_REASON_WATCHER_BATCH`] does NOT
    /// block ranking here, UNLESS it is also wedged (see below) — so a
    /// brain-watcher batch's debounced publication window (many short
    /// per-file critical sections, not one atomic run) no longer fails
    /// every ranked read for its full wall-clock duration. A leftover
    /// watcher-batch reason older than
    /// [`crate::index_publication::WATCHER_BATCH_EXCEPTION_MAX_AGE`]
    /// (or with no timestamp) still blocks: that is how a 5.8h
    /// `index_repo` parse inherited a debounce exception.
    ///
    /// This is deliberately NARROWER than a general "serve the old
    /// generation" mechanism (see the nw-475 follow-up design item) — it
    /// only recognizes the ONE reason a watcher batch stamps, and everything
    /// else (an ordinary `index` run, an unattributed or undeterminable
    /// marker) still fails closed exactly as before.
    ///
    /// **Wedged watcher-batch markers still block.** A marker left behind by
    /// a watcher that crashed or otherwise never finalized is exactly as
    /// stale as an abandoned `index` marker, so this cannot unconditionally
    /// trust the reason field forever — it must also confirm a writer is
    /// still plausibly in flight. Unlike
    /// `nestweaver_engine::index_publication::IndexPublicationStatus::is_wedged`
    /// (which additionally carries PID-liveness diagnostics this crate has
    /// no `libc` dependency for), this needs only
    /// [`write_lease_state`](crate::write_lease_state), which IS available
    /// here: `Some(true)` (the canonical writer lease is held) means a live
    /// writer could still legitimately finish this publication, so ranking
    /// proceeds; `Some(false)` or `None` means no writer can complete it,
    /// which is exactly wedged, so ranking still refuses. This mirrors
    /// `IndexPublicationStatus::is_wedged`'s own branch on
    /// `writer_authority_held` — the two agree in every case that matters
    /// here, because `is_wedged` does not actually branch on PID liveness
    /// either; that field is diagnostic-only.
    ///
    /// [`is_index_publication_dirty`](Self::is_index_publication_dirty)
    /// itself is intentionally UNCHANGED: `brain_status`'s disclosure, the
    /// response-cache bypass in `nestweaver-mcp`, and
    /// `wait_out_index_publication`'s short-circuit all keep reporting the
    /// raw marker-exists fact, because a watcher-batch marker genuinely IS a
    /// dirty publication — it is just one ranked reads may now answer
    /// through, with disclosure, rather than one that silently looks clean.
    pub fn index_publication_blocks_ranking(&self) -> bool {
        let Some(path) = self.db_path.as_ref() else {
            return false;
        };
        match crate::index_publication::read_marker(path) {
            crate::index_publication::MarkerState::Absent => false,
            crate::index_publication::MarkerState::Undeterminable(_) => true,
            crate::index_publication::MarkerState::Present(record) => {
                // Reason alone is not enough: a leftover watcher-batch
                // payload while `index_repo` holds the write lease for hours
                // is a full publication, not a debounce window.
                !(crate::index_publication::watcher_batch_ranking_exception_applies(&record)
                    && matches!(crate::write_lease_state(path), crate::WriteLeaseState::Held))
            }
        }
    }

    fn index_publication_marker_for(db_path: &Path) -> PathBuf {
        crate::index_publication::marker_path(db_path)
    }

    /// Path of this store's durable publication marker, when it is file-backed.
    /// In-memory stores have no marker (and nothing to reconcile on a later
    /// open), so they return `None`.
    pub fn index_publication_marker_path(&self) -> Option<PathBuf> {
        self.db_path
            .as_deref()
            .map(Self::index_publication_marker_for)
    }

    /// Three-state read of this store's publication marker. Unlike
    /// [`Self::is_index_publication_dirty`], which collapses "cannot tell" into
    /// "dirty", this preserves the distinction recovery depends on.
    pub fn index_publication_marker_state(&self) -> crate::index_publication::MarkerState {
        match self.db_path.as_deref() {
            Some(path) => crate::index_publication::read_marker(path),
            None => crate::index_publication::MarkerState::Absent,
        }
    }

    /// Poll the FILE-BACKED dirty check until the publication is clean or
    /// `timeout` elapses. Returns true when the publication is clean.
    ///
    /// This deliberately polls [`Self::is_index_publication_dirty`] rather than
    /// waiting on `index_publication_lease.available`. That condition variable
    /// is **in-process**: the MCP reader commonly runs in a different process
    /// from the indexing writer and opens the store read-only, so the condvar
    /// can never fire for it and an in-process test of a condvar-based wait
    /// would pass for the wrong reason. The marker file is genuinely
    /// cross-process.
    ///
    /// It also deliberately does NOT acquire the publication lease. Acquisition
    /// is exclusive and blocking, so a waiting reader would serialize every
    /// other reader behind the writer — turning a latency blip into an outage.
    pub fn wait_until_index_publication_clean(&self, timeout: std::time::Duration) -> bool {
        self.wait_until_index_publication_clean_interruptible(timeout, &|| false)
    }

    /// [`Self::wait_until_index_publication_clean`], but polls `abort` on every
    /// iteration and gives up early when it returns true.
    ///
    /// The MCP dispatch boundary already threads a cancellation flag for query
    /// timeouts and client disconnects. Without this, a cancelled call would
    /// still sleep out the whole budget before noticing nobody is listening.
    pub fn wait_until_index_publication_clean_interruptible(
        &self,
        timeout: std::time::Duration,
        abort: &dyn Fn() -> bool,
    ) -> bool {
        if !self.is_index_publication_dirty() {
            return true;
        }
        if timeout.is_zero() || abort() {
            return false;
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut backoff = std::time::Duration::from_millis(5);
        let max_backoff = std::time::Duration::from_millis(100);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return !self.is_index_publication_dirty();
            }
            std::thread::sleep(backoff.min(remaining));
            if !self.is_index_publication_dirty() {
                return true;
            }
            if abort() {
                return false;
            }
            backoff = (backoff * 2).min(max_backoff);
        }
    }

    /// Path to the `<db>.generation` sidecar. For in-memory stores (no
    /// `db_path`) this returns a relative `.generation` path that is never
    /// actually read or written — `load_graph_generation` no-ops on absence
    /// and persistence is only triggered through the path-taking helpers.
    pub(crate) fn generation_sidecar_path(&self) -> PathBuf {
        match &self.db_path {
            Some(p) => {
                let mut s = p.as_os_str().to_owned();
                s.push(".generation");
                PathBuf::from(s)
            }
            None => PathBuf::from(".generation"),
        }
    }

    // ── Embedding sidecar helpers ────────────────────────────────────────

    /// Load the embedding index from the binary sidecar (`<db>.embeddings.bin`),
    /// falling back to the legacy JSON sidecar (`<db>.embeddings`).
    /// Returns an empty index when neither file exists or both are corrupt.
    fn load_embedding_index(db_path: &Path) -> crate::search::EmbeddingIndex {
        let binary_path = Self::embedding_sidecar_binary_for(db_path);
        if binary_path.exists()
            && let Ok(idx) = crate::search::EmbeddingIndex::load_binary_v2(&binary_path)
        {
            return idx;
        }
        if binary_path.exists() {
            tracing::warn!(
                path = %binary_path.display(),
                "legacy or invalid embedding artifact is unavailable; run a full re-embed for embedding pipeline v2"
            );
        }
        crate::search::EmbeddingIndex::new()
    }

    /// Hand the embedding index the model id recorded in the database's
    /// embedding metadata, so `add_embedding_with_force` can refuse a
    /// same-dimension write from a different model. Read once here — never
    /// per-add — and kept current by `set_embedding_metadata`. A successfully
    /// queried absent row means unconfigured. Any read/decode/validation error
    /// records a degraded semantic identity and disables every semantic
    /// operation while leaving graph and lexical reads available.
    fn load_recorded_embedding_model_into_index(&self) {
        let mut identity_errors = Vec::new();
        let recorded = match self.get_embedding_metadata() {
            Ok(recorded) => recorded.map(|(model_id, _)| model_id),
            Err(error) => {
                identity_errors.push(format!("read embedding metadata: {error}"));
                None
            }
        };
        let pipeline = match self.get_embedding_pipeline() {
            Ok(pipeline) => pipeline,
            Err(error) => {
                identity_errors.push(format!("read embedding pipeline: {error}"));
                None
            }
        };
        let pipeline_fingerprint = pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.fingerprint().ok());
        let mut index = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(envelope) = index.artifact_envelope().cloned() {
            let identity = self.publication_identity().ok().flatten();
            let compatible = identity.as_ref().is_some_and(|identity| {
                envelope.brain_uuid == identity.brain_uuid
                    && envelope.publication_uuid == identity.publication_uuid
            }) && envelope.source_graph_generation <= self.graph_generation()
                && pipeline_fingerprint.as_deref()
                    == envelope.pipeline.fingerprint().ok().as_deref();
            if !compatible {
                tracing::warn!(
                    "embedding-v2 artifact is foreign, stale, or pipeline-incompatible; semantic search is unavailable until a full re-embed"
                );
                index.clear();
            }
        }
        // Trust is carried by the validated/adopted envelope, not inferred
        // from vector count. Keeping that state explicit prevents later format
        // changes from accidentally coupling journal recovery to index size.
        if index.artifact_envelope().is_some()
            && let (Some(db_path), Some(identity), Some(pipeline)) = (
                self.db_path.as_ref(),
                self.publication_identity().ok().flatten(),
                pipeline.clone(),
            )
        {
            let journal = Self::embedding_journal_for(db_path);
            if let Err(error) = index.replay_journal_v2(&journal, &identity, &pipeline) {
                tracing::warn!(%error, "embedding journal is invalid; semantic search is unavailable until a full re-embed");
                index.clear();
                identity_errors.push(format!("replay embedding journal: {error}"));
            }
        }
        if identity_errors.is_empty() {
            *self
                .embedding_identity_error
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
            index.set_recorded_model_id(recorded);
            index.set_recorded_pipeline_fingerprint(pipeline_fingerprint);
            index.set_recorded_pipeline(pipeline.clone());
            if let Some(pipeline) = pipeline {
                index.set_similarity(pipeline.similarity);
            }
        } else {
            let message = format!(
                "embedding identity is unreadable: {}; repair or re-embed from verified database metadata before semantic search or embedding writes",
                identity_errors.join("; ")
            );
            // Keep the exact source chain available to typed semantic
            // operations, but do not spray backend binder/parser text during
            // an otherwise unrelated graph-only command. That output can
            // contain implementation details and can obscure the command's
            // own classified database diagnostic (for example, a schema-less
            // zero-byte database).
            tracing::warn!(
                "semantic subsystem is degraded; typed semantic operations will return repair guidance"
            );
            *self
                .embedding_identity_error
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(message);
            index.clear();
            index.set_recorded_model_id(None);
            index.set_recorded_pipeline_fingerprint(None);
        }
    }

    /// Current semantic-identity degradation, if metadata could not be read or
    /// validated. This is intentionally separate from store-open health so a
    /// daemon can continue serving graph traversal and lexical search.
    pub fn embedding_identity_error(&self) -> Option<String> {
        self.embedding_identity_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Fail a semantic operation under unverified database identity.
    pub fn require_verified_embedding_identity(&self) -> Result<(), StoreError> {
        match self.embedding_identity_error() {
            Some(detail) => Err(StoreError::EmbeddingIdentityUnreadable { detail }),
            None => Ok(()),
        }
    }

    /// Mark the semantic identity verified after a valid metadata pipeline has
    /// been durably written and the in-memory guards have been synchronized.
    pub(crate) fn clear_embedding_identity_error(&self) {
        *self
            .embedding_identity_error
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// Compute the legacy JSON sidecar path for a given database path.
    fn embedding_sidecar_json_for(db_path: &Path) -> std::path::PathBuf {
        let mut s = db_path.as_os_str().to_owned();
        s.push(".embeddings");
        std::path::PathBuf::from(s)
    }

    /// Compute the binary sidecar path for a given database path.
    fn embedding_sidecar_binary_for(db_path: &Path) -> std::path::PathBuf {
        let mut s = db_path.as_os_str().to_owned();
        s.push(".embeddings.bin");
        std::path::PathBuf::from(s)
    }

    fn embedding_journal_for(db_path: &Path) -> std::path::PathBuf {
        let mut value = db_path.as_os_str().to_owned();
        value.push(".embeddings.journal");
        std::path::PathBuf::from(value)
    }

    /// Return the path to the embedding sidecar file (binary format),
    /// or `None` for in-memory stores.
    pub fn embedding_sidecar_path(&self) -> Option<std::path::PathBuf> {
        self.db_path
            .as_ref()
            .map(|p| Self::embedding_sidecar_binary_for(p))
    }

    /// Return the dedicated per-scope regex-v3 sidecar root.
    pub fn regex_sidecar_root(&self) -> Option<std::path::PathBuf> {
        self.db_path
            .as_ref()
            .map(|path| {
                let mut value = path.as_os_str().to_owned();
                value.push(".regex-v3");
                std::path::PathBuf::from(value)
            })
            .or_else(|| {
                self.regex_ephemeral_root
                    .as_ref()
                    .map(|root| root.path().join("regex-v3"))
            })
    }

    /// Add an embedding to the in-memory index without saving to disk.
    /// Use `flush_embedding_index` after a batch of additions to persist.
    ///
    /// Returns `false` when the dimension guard rejects the vector — callers
    /// must not count a rejected embedding as stored.
    ///
    /// This entry point names no producing model, so the recorded-model guard
    /// is skipped (unknown producer); explicit embed runs should use
    /// [`add_embedding_with_force`], which takes the model id.
    ///
    /// [`add_embedding_with_force`]: GraphStore::add_embedding_with_force
    #[must_use = "a false return means the dimension guard rejected the embedding"]
    pub fn add_embedding(&self, uid: &str, embedding: Vec<f32>) -> bool {
        if self.require_verified_embedding_identity().is_err() {
            return false;
        }
        let mut idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.add(uid, embedding, false)
    }

    /// Add an embedding produced by `model_id`. Returns `false` when a guard
    /// rejects the vector: the dimension guard, or — when the database has a
    /// recorded embedding model — a same-dimension write from a different
    /// model, unless `force` is set (a `--force` run re-embeds everything).
    #[must_use = "a false return means a guard rejected the embedding"]
    pub fn add_embedding_with_force(
        &self,
        uid: &str,
        embedding: Vec<f32>,
        model_id: &str,
        force: bool,
    ) -> bool {
        if self.require_verified_embedding_identity().is_err() {
            return false;
        }
        let mut idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.add_with_model(uid, embedding, Some(model_id), force)
    }

    #[must_use = "a false return means a pipeline or dimension guard rejected the embedding"]
    pub fn add_embedding_with_pipeline(
        &self,
        uid: &str,
        embedding: Vec<f32>,
        pipeline: &nestweaver_schema::EmbeddingPipelineV2,
        force: bool,
    ) -> bool {
        if self.require_verified_embedding_identity().is_err() {
            return false;
        }
        let mut index = self
            .embedding_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        index.add_with_pipeline(uid, embedding, pipeline, force)
    }

    /// Compare a proposed pipeline with the cached recorded producer without per-vector database reads.
    pub fn embedding_pipeline_mismatch(
        &self,
        incoming: &nestweaver_schema::EmbeddingPipelineV2,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        self.require_verified_embedding_identity()?;
        let index = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if index.is_empty() {
            return Ok(None);
        }
        index.pipeline_mismatch(incoming).map_err(StoreError::Query)
    }

    /// Re-arm the embedding index's once-per-run force-clear guard. Call at
    /// the start of an embed run — matters for long-lived stores (the daemon)
    /// where the index outlives individual embed runs.
    pub fn reset_embedding_force_guard(&self) {
        let mut idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.reset_force_guard();
    }

    /// Check whether the embedding index already has an entry for `uid`.
    pub fn has_embedding(&self, uid: &str) -> bool {
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.get(uid).is_some()
    }

    /// Persist the in-memory embedding index to the binary sidecar file.
    /// No-op for in-memory stores.
    pub fn flush_embedding_index(&self) -> Result<(), StoreError> {
        self.require_verified_embedding_identity()?;
        let mut idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(path) = self.embedding_sidecar_path() {
            if idx.is_empty() && !idx.has_pending_deltas() {
                return Ok(());
            }
            let identity = self.publication_identity()?.ok_or_else(|| {
                StoreError::Query("embedding v2 requires publication identity".to_string())
            })?;
            let pipeline = self.get_embedding_pipeline()?.ok_or_else(|| {
                StoreError::Query(
                    "embedding vectors have no pipeline-v2 metadata; run a full re-embed"
                        .to_string(),
                )
            })?;
            let persisted_fingerprint = pipeline.fingerprint().map_err(|error| {
                StoreError::Query(format!(
                    "fingerprint persisted embedding pipeline before flush: {error}"
                ))
            })?;
            let producer_fingerprint = idx.recorded_pipeline_fingerprint().ok_or_else(|| {
                StoreError::Query(
                    "embedding index producer pipeline is unverified; refusing to persist vectors"
                        .to_string(),
                )
            })?;
            if producer_fingerprint != persisted_fingerprint.as_str() {
                return Err(StoreError::Query(format!(
                    "embedding index producer pipeline fingerprint {producer_fingerprint} does not match persisted database fingerprint {persisted_fingerprint}; refusing to persist vectors under stale metadata"
                )));
            }
            let db_path = self
                .db_path
                .as_ref()
                .expect("sidecar path requires database path");
            let journal = Self::embedding_journal_for(db_path);
            let base_exists = match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => true,
                Ok(_) => {
                    return Err(StoreError::Query(format!(
                        "embedding-v2 base {} is not a regular file",
                        path.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => {
                    return Err(StoreError::Query(format!(
                        "inspect embedding-v2 base {}: {error}",
                        path.display()
                    )));
                }
            };
            // Path existence alone does not make a base trustworthy. A legacy,
            // corrupt, foreign, or pipeline-incompatible file is deliberately
            // cleared during open and therefore has no adopted envelope. The
            // next successful embed must replace that file with a complete v2
            // base instead of appending deltas to an unusable foundation.
            // A base that fails its payload checksum is NOT a foundation to
            // append to. Before the checksum was deferred, such a file errored
            // at load and was cleared, so it had no envelope and the comment
            // above held automatically. It now loads structurally and KEEPS its
            // envelope, so without this the flush appended a journal to an
            // unusable base and compaction later refused to replace it —
            // leaving semantic search dead forever while the error told the
            // operator to re-embed.
            if base_exists && idx.base_is_corrupt() {
                if idx.overlay_len() == 0 {
                    // Nothing new to write. Rewriting now would replace the
                    // corrupt file with an EMPTY one and lose the UID list too,
                    // so refuse and let the operator re-embed first.
                    return Err(StoreError::EmbeddingArtifactCorrupt);
                }
                idx.discard_corrupt_base();
            }
            let trusted_base_exists = base_exists && idx.artifact_envelope().is_some();
            if !trusted_base_exists {
                idx.save_binary_v2(&path, &identity, self.graph_generation(), &pipeline)
                    .map_err(|e| StoreError::Query(format!("save embedding-v2 sidecar: {e}")))?;
                idx.adopt_binary_v2(&path).map_err(|error| {
                    StoreError::Query(format!("reopen embedding-v2 sidecar: {error}"))
                })?;
                crate::durable_sidecar::remove_file_durable_if_exists(&journal).map_err(
                    |error| StoreError::Query(format!("retire embedding journal: {error}")),
                )?;
            } else {
                idx.append_journal_v2(&journal, &identity, &pipeline)
                    .map_err(|e| StoreError::Query(format!("append embedding journal: {e}")))?;
                if idx.should_compact_journal(&journal) {
                    idx.save_binary_v2(&path, &identity, self.graph_generation(), &pipeline)
                        .map_err(|e| {
                            StoreError::Query(format!("compact embedding-v2 sidecar: {e}"))
                        })?;
                    idx.adopt_binary_v2(&path).map_err(|error| {
                        StoreError::Query(format!("reopen compacted embedding-v2 sidecar: {error}"))
                    })?;
                    crate::durable_sidecar::remove_file_durable_if_exists(&journal).map_err(
                        |error| {
                            StoreError::Query(format!(
                                "retire compacted embedding journal: {error}"
                            ))
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Fold the append journal into a complete sibling-safe base snapshot.
    /// Backup/cutover paths use this to package one self-contained artifact.
    pub fn compact_embedding_index(&self) -> Result<(), StoreError> {
        self.require_verified_embedding_identity()?;
        let mut index = self
            .embedding_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // NOT `is_empty()`, which is `len() == 0` and counts only LIVE vectors.
        // An index whose rows are ALL tombstoned reports itself empty, so the
        // old guard returned early on the MAXIMUM-reclaim case and left every
        // dead row on disk permanently — a brain that removed all its repos
        // could never reclaim its sidecar. Compaction has work whenever there
        // is anything to write or anything to drop.
        if index.is_empty() && index.tombstoned_len() == 0 {
            return Ok(());
        }
        let Some(path) = self.embedding_sidecar_path() else {
            return Ok(());
        };
        let identity = self.publication_identity()?.ok_or_else(|| {
            StoreError::Query("embedding compaction requires publication identity".to_string())
        })?;
        let pipeline = self.get_embedding_pipeline()?.ok_or_else(|| {
            StoreError::Query("embedding compaction requires pipeline-v2 metadata".to_string())
        })?;
        index
            .save_binary_v2(&path, &identity, self.graph_generation(), &pipeline)
            .map_err(|error| StoreError::Query(format!("compact embedding-v2 sidecar: {error}")))?;
        index.adopt_binary_v2(&path).map_err(|error| {
            StoreError::Query(format!("reopen compacted embedding-v2 sidecar: {error}"))
        })?;
        let journal = Self::embedding_journal_for(
            self.db_path
                .as_ref()
                .expect("embedding sidecar requires database path"),
        );
        crate::durable_sidecar::remove_file_durable_if_exists(&journal)
            .map_err(|error| StoreError::Query(format!("retire embedding journal: {error}")))?;
        Ok(())
    }

    /// Durably flush and stage the authoritative embedding artifact without
    /// allowing an embedding writer to interleave between the recorded
    /// metadata/count and the copied bytes.
    pub fn stage_embeddings_for_snapshot(
        &self,
        destination: &Path,
    ) -> Result<EmbeddingSnapshotLease<'_>, StoreError> {
        self.require_verified_embedding_identity()?;
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let count = u64::try_from(idx.len())
            .map_err(|_| StoreError::Query("embedding count does not fit u64".to_string()))?;
        let index_dimension = u32::try_from(idx.dimension().unwrap_or(0))
            .map_err(|_| StoreError::Query("embedding dimension does not fit u32".to_string()))?;
        let pipeline = self.get_embedding_pipeline()?;

        let (model_id, dimension) = match pipeline.as_ref() {
            Some(pipeline) => {
                let dimension = pipeline.produced_dimension;
                if count > 0 && dimension != index_dimension {
                    return Err(StoreError::Query(format!(
                        "embedding metadata dimension {dimension} does not match sidecar dimension {index_dimension}"
                    )));
                }
                (
                    pipeline.model_id.clone(),
                    if count > 0 { dimension } else { 0 },
                )
            }
            None if count > 0 => {
                return Err(StoreError::Query(
                    "embedding sidecar contains vectors but database embedding metadata is absent; re-embed before taking a snapshot"
                        .to_string(),
                ));
            }
            None => (String::new(), 0),
        };

        // An empty semantic index has no artifact. Requiring or inventing a
        // pipeline for zero vectors would falsely claim a semantic space and
        // make graph-only snapshots impossible.
        if count == 0 {
            return Ok(EmbeddingSnapshotLease {
                state: EmbeddingSnapshotState {
                    model_id,
                    dimension,
                    count,
                },
                _guard: idx,
            });
        }

        // Flush the canonical sidecar first, then serialize the exact same
        // mutex-protected index into the snapshot staging directory. Both
        // writes use atomic_replace_file (file fsync + rename + parent fsync).
        if let Some(path) = self.embedding_sidecar_path() {
            let identity = self.publication_identity()?.ok_or_else(|| {
                StoreError::Query("embedding snapshot requires publication identity".to_string())
            })?;
            let pipeline = pipeline.as_ref().ok_or_else(|| {
                StoreError::Query("embedding snapshot requires pipeline-v2 metadata".to_string())
            })?;
            idx.save_binary_v2(&path, &identity, self.graph_generation(), pipeline)
                .map_err(|error| {
                    StoreError::Query(format!("flush embedding-v2 sidecar: {error}"))
                })?;
        }
        let identity = self.publication_identity()?.ok_or_else(|| {
            StoreError::Query("embedding snapshot requires publication identity".to_string())
        })?;
        let pipeline = pipeline.as_ref().ok_or_else(|| {
            StoreError::Query("embedding snapshot requires pipeline-v2 metadata".to_string())
        })?;
        idx.save_binary_v2(destination, &identity, self.graph_generation(), pipeline)
            .map_err(|error| StoreError::Query(format!("stage embedding-v2 sidecar: {error}")))?;

        Ok(EmbeddingSnapshotLease {
            state: EmbeddingSnapshotState {
                model_id,
                dimension,
                count,
            },
            _guard: idx,
        })
    }
    /// Tombstone embeddings for symbols an index run deleted from one repo,
    /// and persist the result.
    ///
    /// This is the targeted counterpart to [`reconcile_embedding_index`], and
    /// the fix for nw-204: every whole-graph delete path (repo removal, prune,
    /// purge, merge, vault removal) already reconciles, but the ordinary
    /// index-publication epilogue did not — and that is where the vast
    /// majority of node deletions actually happen (a file deleted, a file
    /// re-parsed into fewer symbols, a scope or size-cap change). Untombstoned
    /// vectors are not merely wasted disk: `vector_search_cancellable` filters
    /// on `deleted_base_uids`, so a UID missing from that set is SCORED, and a
    /// dead vector outranking a live one silently consumes a top-k slot.
    ///
    /// `deleted_uids` is the raw delete list, which is deliberately allowed to
    /// contain UIDs that are still live: an incremental re-index deletes a
    /// file's symbols and re-inserts most of them under the same UIDs. This
    /// function re-reads the live symbols of `touched_files` from the
    /// POST-COMMIT graph and tombstones only the difference, so callers cannot
    /// cause live vectors to be dropped by passing the delete list verbatim.
    /// Call it AFTER the index transaction commits; calling it mid-transaction
    /// would see the deletions but not the re-inserts and would tombstone the
    /// whole file.
    ///
    /// `touched_files` MUST cover every file `deleted_uids` came from, or a
    /// still-live symbol in an unlisted file would be read as dead. Scoping to
    /// those files rather than the whole repo is what keeps this affordable on
    /// the watcher's per-save path; see `symbol_uids_for_files`.
    ///
    /// Returns the number of vectors removed.
    ///
    /// [`reconcile_embedding_index`]: Self::reconcile_embedding_index
    /// Tombstone the embeddings of vault nodes that a delete removed for good.
    ///
    /// The vault half of the graph had NO synchronous tombstoning at all: a
    /// `brain refresh` that dropped 200 notes left every note and heading
    /// vector live and scored, and only a writable daemon's periodic
    /// reconciler ever repaired it — so a CLI-only run, or a read-only daemon
    /// (which does not spawn the reconciler), leaked indefinitely.
    ///
    /// Takes CANDIDATES collected before the delete and applies the same
    /// liveness difference the symbol path uses: an EDITED note is deleted and
    /// re-inserted under the same UID, so tombstoning the raw candidate list
    /// would drop live vectors — a far worse bug than the orphans it fixes.
    pub fn tombstone_deleted_vault_embeddings(
        &self,
        candidate_uids: &[String],
    ) -> Result<usize, StoreError> {
        if candidate_uids.is_empty() {
            return Ok(0);
        }
        let live = self.live_vault_node_uids(candidate_uids)?;
        let dead: Vec<String> = candidate_uids
            .iter()
            .filter(|uid| !live.contains(uid.as_str()))
            .cloned()
            .collect();
        if dead.is_empty() {
            return Ok(0);
        }
        let removed = {
            let mut idx = self
                .embedding_index
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            idx.tombstone_uids(&dead)
        };
        // Nothing was held for those UIDs, so a flush would rewrite the
        // sidecar for no change — same reasoning as the symbol path.
        if removed == 0 {
            return Ok(0);
        }
        self.flush_embedding_index()?;
        Ok(removed)
    }

    /// Tombstone the embeddings of exactly `uids`, live or not, so the next
    /// non-forced embed pass re-embeds them. For a caller that knows these
    /// nodes' text changed under an unchanged UID (a publication rebuild
    /// re-indexing a changed source into its staged slot); the deletion paths
    /// above must keep using their liveness difference instead.
    pub fn tombstone_embeddings(&self, uids: &[String]) -> Result<usize, StoreError> {
        if uids.is_empty() {
            return Ok(0);
        }
        let removed = {
            let mut idx = self
                .embedding_index
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            idx.tombstone_uids(uids)
        };
        if removed == 0 {
            return Ok(0);
        }
        self.flush_embedding_index()?;
        Ok(removed)
    }

    pub fn tombstone_deleted_symbol_embeddings(
        &self,
        repo_uid: &str,
        touched_files: &[String],
        deleted_uids: &[String],
    ) -> Result<usize, StoreError> {
        if deleted_uids.is_empty() {
            return Ok(0);
        }
        // For an index without vectors there is nothing for this targeted
        // pass to retire. Do not fetch graph liveness or hold this mutex
        // across the database read. Publication still runs its authoritative
        // reconciliation and durable recovery.
        if self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return Ok(0);
        }
        let live = self.symbol_uids_for_files(repo_uid, touched_files)?;
        let dead: Vec<String> = deleted_uids
            .iter()
            .filter(|uid| !live.contains(uid.as_str()))
            .cloned()
            .collect();
        if dead.is_empty() {
            return Ok(0);
        }
        let removed = {
            let mut idx = self
                .embedding_index
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            idx.tombstone_uids(&dead)
        };
        // Nothing was actually held for those UIDs (deleted before an embed
        // pass ever reached them, or already tombstoned). Flushing would
        // rewrite the sidecar for no change, so leave the artifact and its
        // journal untouched. This is also what keeps the common watcher save —
        // a file whose symbols were never embedded — off the disk entirely.
        if removed == 0 {
            return Ok(0);
        }
        self.flush_embedding_index()?;
        Ok(removed)
    }

    /// Whether the embedding sidecar carries enough dead weight to be worth
    /// rewriting.
    ///
    /// Ratio-triggered, matching the Lucene/Elasticsearch and Milvus shape:
    /// reclaim on deleted-fraction rather than on ceremony or a manual command,
    /// because the cost of carrying tombstones grows monotonically and nobody
    /// runs hygiene commands on a schedule.
    ///
    /// DELIBERATELY NOT CONSULTED BY `flush_embedding_index`. The per-save
    /// watcher path flushes, and compaction rewrites the entire base — on a
    /// real brain that is over a gigabyte. Firing THIS trigger from a flush
    /// would put a multi-hundred-millisecond rewrite inside a file save. The
    /// daemon's reconcile loop is the intended caller: writers enqueue, the
    /// relay drains.
    ///
    /// PRECISION, because the weaker claim is the true one: this removes the
    /// RATIO trigger from the save path, not every rewrite. `flush_embedding_index`
    /// still compacts when the JOURNAL crosses its size/record threshold, and
    /// that can now be reached by tombstone deltas as well as upserts. That
    /// trigger is what bounds journal growth, so removing it would trade a
    /// bounded latency spike for an unbounded file — a worse deal. The
    /// worst case on a save is therefore one base rewrite per ~10k journal
    /// records, not one per threshold-crossing delete.
    ///
    /// The absolute floor keeps a nearly-empty index from rewriting itself
    /// over a handful of vectors, where the ratio is noisy and the reclaim is
    /// worth nothing.
    pub fn should_compact_embeddings(&self) -> bool {
        let occupancy = self.embedding_index_occupancy();
        occupancy.tombstoned >= EMBEDDING_COMPACT_MIN_TOMBSTONES
            && occupancy.tombstone_ratio() >= EMBEDDING_COMPACT_TOMBSTONE_RATIO
    }

    /// Live, tombstoned, and stored vector counts for the embedding sidecar.
    ///
    /// `stored` is what the base file physically holds, `live` is what a query
    /// can actually match, and `tombstoned` is the reclaimable difference.
    /// Surfacing all three is deliberate: a 52%-dead index reported itself as
    /// "ready" for weeks because status had no way to express the gap.
    pub fn embedding_index_occupancy(&self) -> EmbeddingIndexOccupancy {
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (live, tombstoned, stored) = idx.occupancy();
        EmbeddingIndexOccupancy {
            live,
            tombstoned,
            stored,
        }
    }

    /// Remove embeddings for graph nodes that no longer exist, update the
    /// live index, and persist the repaired binary sidecar.
    ///
    /// The live UID set is read after graph mutation, so partial multi-step
    /// deletes preserve vectors for nodes that survived. Once the binary
    /// sidecar is durable, the legacy JSON fallback is removed so a later
    /// binary read failure cannot resurrect stale vectors.
    pub fn reconcile_embedding_index(&self) -> Result<usize, StoreError> {
        let stages = self.reconcile_embedding_index_stages()?;
        stages.canonical_persistence?;
        if let Some(retirement) = stages.legacy_retirement {
            retirement?;
        }
        Ok(stages.removed)
    }

    /// Reconcile the live embedding index while retaining typed persistence
    /// and legacy-retirement results for aggregate deletion finalizers.
    pub fn reconcile_embedding_index_stages(
        &self,
    ) -> Result<EmbeddingIndexReconciliation, StoreError> {
        let live_uids = self.live_embedding_node_uids()?;
        let removed = {
            let mut idx = self
                .embedding_index
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            idx.retain_uids(&live_uids)
        };

        let canonical_persistence = self.flush_embedding_index();
        let legacy_retirement = if canonical_persistence.is_ok() {
            self.db_path.as_ref().map(|db_path| {
                let legacy_path = Self::embedding_sidecar_json_for(db_path);
                crate::durable_sidecar::remove_file_durable_if_exists(&legacy_path).map_err(
                    |error| {
                        StoreError::Query(format!(
                            "remove legacy embedding sidecar {}: {error}",
                            legacy_path.display()
                        ))
                    },
                )
            })
        } else {
            None
        };

        Ok(EmbeddingIndexReconciliation {
            removed,
            canonical_persistence,
            legacy_retirement,
        })
    }

    /// Perform a vector similarity search over the embedding index.
    /// Returns `(uid, cosine_similarity)` pairs sorted descending, or `Err` for
    /// a corrupt embedding artifact.
    ///
    /// The infallible `vector_search` that used to sit here was removed rather
    /// than left deprecated. It could not represent
    /// `EmbeddingArtifactCorrupt`, so it `.expect()`ed — and the publication
    /// startup smoke calls this path, where a panic would unwind past the
    /// rollback a failed smoke exists to trigger. Deprecation labels that
    /// hazard; it does not remove it, and `#[allow(deprecated)]` or a build
    /// without `-D warnings` reopens it. Nothing called it, and these crates
    /// are not published to crates.io (the release pipeline ships an npm
    /// binary wrapper), so there was no external source compatibility to keep.
    pub fn try_vector_search(
        &self,
        query_embedding: &[f32],
        limit: usize,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        self.vector_search_cancellable(query_embedding, limit, None)
    }

    /// Like [`try_vector_search`](Self::try_vector_search), but threads a
    /// cooperative cancellation flag into
    /// the parallel embedding scan. `cancel = None` is the original behavior;
    /// a tripped flag yields `Err(StoreError::Cancelled(_))` rather than a
    /// silently-truncated (and cacheable) empty result.
    pub fn vector_search_cancellable(
        &self,
        query_embedding: &[f32],
        limit: usize,
        cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        self.require_verified_embedding_identity()?;
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.vector_search_cancellable(query_embedding, limit, cancel)
    }

    /// Perform a filtered vector similarity search over the embedding index.
    /// Only embeddings whose UID contains `uid_prefix` are considered.
    /// When `uid_prefix` is `None`, behaves identically to `try_vector_search`.
    pub fn vector_search_filtered(
        &self,
        query_embedding: &[f32],
        limit: usize,
        uid_prefix: Option<&str>,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        self.require_verified_embedding_identity()?;
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.vector_search_filtered(query_embedding, limit, uid_prefix)
    }

    /// Return the dimensionality of embeddings in the sidecar index,
    /// or `None` if no embeddings are stored.
    pub fn embedding_index_dimension(&self) -> Option<usize> {
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.dimension()
    }

    /// Number of embeddings in the sidecar index.
    pub fn embedding_count(&self) -> usize {
        let idx = self
            .embedding_index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        idx.len()
    }

    /// P0.2: bump the `graph_generation` counter and persist it to this
    /// store's `<db>.generation` sidecar. No-op persistence for in-memory
    /// stores (the in-memory bump still happens). Call this at the end of any
    /// graph-mutating operation so later short-lived processes observe the
    /// bump without a running daemon.
    pub fn bump_and_persist_generation(&self) {
        if self.db_path.is_some() {
            let path = self.generation_sidecar_path();
            self.bump_and_persist_graph_generation(&path);
        } else {
            self.bump_graph_generation();
        }
    }

    /// Return a new connection to the underlying database.
    /// Bound a synchronous read operation's database queries by one shared
    /// deadline. Nested calls may shorten, but cannot extend, an outer budget.
    /// Callers must not perform writes inside this scope: an interrupted write
    /// has different transaction/recovery requirements from a partial read.
    pub fn with_read_deadline<T>(
        &self,
        deadline: std::time::Instant,
        operation: impl FnOnce() -> T,
    ) -> T {
        let previous = READ_DEADLINE.get();
        let _restore = ReadDeadlineRestore(previous);
        READ_DEADLINE.set(Some(previous.map_or(deadline, |outer| outer.min(deadline))));
        operation()
    }

    /// Cooperatively stop Rust-side decoding or graph work inside a scoped read.
    /// With no active scope this leaves ordinary reads unchanged.
    pub fn check_read_deadline() -> Result<(), StoreError> {
        if READ_DEADLINE
            .get()
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(StoreError::Cancelled(crate::CancelReason::Timeout));
        }
        Ok(())
    }

    pub(crate) fn conn(&self) -> Result<StoreConnection<'_>, StoreError> {
        self.db.wait_out_hold_off();
        let open = self
            .db
            .gate
            .read()
            .unwrap_or_else(|error| error.into_inner());
        // SAFETY: the shared guard `open` is held (inside the returned
        // `StoreConnection`) for as long as this reference is used; the cell is
        // only replaced under the exclusive guard. See `ReopenableDatabase`.
        let db = unsafe { &*self.db.cell.get() }.as_ref().ok_or_else(|| {
            StoreError::Database(format!(
                "{} is closed while it reopens after an interrupted checkpoint (last \
                 attempt: {}); the reopen is retried automatically",
                self.db_path
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "the graph".to_string()),
                self.reopen_failure()
                    .unwrap_or_else(|| "in progress".to_string())
            ))
        })?;
        let registration = self.db.native_admission.register_connection();
        let conn = StoreConnection {
            conn: std::mem::ManuallyDrop::new(lbug::Connection::new(db)?),
            configured_timeout_ms: std::sync::atomic::AtomicU64::new(0),
            native_call: std::sync::Mutex::new(()),
            #[cfg(test)]
            native_timeout_ms: std::sync::atomic::AtomicU64::new(0),
            _native_registration: Some(registration),
            _open: Some(open),
            deferred: Some(&self.pending_reopen),
            explicit_transaction: std::sync::atomic::AtomicBool::new(false),
            bulk_copy_pending: std::sync::atomic::AtomicBool::new(false),
            native_admission: Some(&self.db.native_admission),
        };
        if let Some(deadline) = READ_DEADLINE.get() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(StoreError::Cancelled(crate::CancelReason::Timeout));
            }
            // Apply the remaining budget only for each scoped native call.
            // A connection retained after this scope keeps its caller timer.
        }
        Ok(conn)
    }

    fn publication_meta_value_on(
        conn: &crate::db::StoreConnection<'_>,
        key: &str,
    ) -> Result<Option<String>, StoreError> {
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $key}) RETURN m.value")
            .map_err(|error| StoreError::Query(format!("prepare publication identity: {error}")))?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![("key", lbug::Value::String(key.to_string()))],
            )
            .map_err(|error| StoreError::Query(format!("read publication identity: {error}")))?;
        rows.next()
            .map(|row| crate::read::extract_string(&row, 0))
            .transpose()
    }

    fn create_publication_meta_on(
        conn: &crate::db::StoreConnection<'_>,
        key: &str,
        value: &str,
    ) -> Result<(), StoreError> {
        let mut statement = conn
            .prepare("CREATE (:Meta {key: $key, value: $value})")
            .map_err(|error| StoreError::Query(format!("prepare publication identity: {error}")))?;
        conn.execute(
            &mut statement,
            vec![
                ("key", lbug::Value::String(key.to_string())),
                ("value", lbug::Value::String(value.to_string())),
            ],
        )
        .map_err(|error| StoreError::Query(format!("write publication identity: {error}")))?;
        Ok(())
    }

    fn update_publication_meta_on(
        conn: &crate::db::StoreConnection<'_>,
        key: &str,
        value: &str,
    ) -> Result<(), StoreError> {
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $key}) SET m.value = $value")
            .map_err(|error| StoreError::Query(format!("prepare publication identity: {error}")))?;
        conn.execute(
            &mut statement,
            vec![
                ("key", lbug::Value::String(key.to_string())),
                ("value", lbug::Value::String(value.to_string())),
            ],
        )
        .map_err(|error| StoreError::Query(format!("update publication identity: {error}")))?;
        Ok(())
    }

    /// Read the database-bound identity. A legacy read-only database may have
    /// neither key and returns `None`; a partial or malformed identity is an
    /// error because silently inventing the missing half could attach foreign
    /// artifacts to this graph.
    pub fn publication_identity(&self) -> Result<Option<PublicationIdentity>, StoreError> {
        let conn = self.conn()?;
        let read = if self.access_mode == GraphStoreAccessMode::LegacyEngineReadOnly {
            Self::meta_value_by_scan
        } else {
            Self::publication_meta_value_on
        };
        let brain_uuid = read(&conn, BRAIN_UUID_META_KEY)?;
        let publication_uuid = read(&conn, PUBLICATION_UUID_META_KEY)?;
        match (brain_uuid, publication_uuid) {
            (None, None) => Ok(None),
            (Some(brain_uuid), Some(publication_uuid)) => {
                let identity = PublicationIdentity {
                    brain_uuid,
                    publication_uuid,
                };
                identity.validate()?;
                Ok(Some(identity))
            }
            (brain_uuid, publication_uuid) => Err(StoreError::Query(format!(
                "incomplete publication identity: brain_uuid={}, publication_uuid={}; repair or rebuild the database",
                brain_uuid.is_some(),
                publication_uuid.is_some()
            ))),
        }
    }

    /// Initialize identity for a new or legacy writable database exactly once.
    /// Both keys are committed in one LadybugDB transaction. Existing identity
    /// is validated and returned unchanged.
    pub fn ensure_publication_identity(&self) -> Result<PublicationIdentity, StoreError> {
        if let Some(identity) = self.publication_identity()? {
            return Ok(identity);
        }

        let identity = PublicationIdentity::new_brain();
        self.initialize_publication_identity(&identity)
    }

    /// Assert that this store is the brain selected by configuration.
    /// UUID spellings are compared by value rather than text so alternate
    /// encodings cannot bypass the binding.
    pub fn assert_brain_uuid(&self, expected: &str) -> Result<PublicationIdentity, StoreError> {
        let expected = uuid::Uuid::parse_str(expected).map_err(|error| {
            StoreError::Query(format!("invalid expected_brain_uuid '{expected}': {error}"))
        })?;
        if expected.is_nil() {
            return Err(StoreError::Query(
                "invalid expected_brain_uuid: nil UUID is not a data identity".to_string(),
            ));
        }
        let identity = self.publication_identity()?.ok_or_else(|| {
            StoreError::Query(
                "database has no publication identity; open it writable to initialize identity before binding it to configuration"
                    .to_string(),
            )
        })?;
        let actual = uuid::Uuid::parse_str(&identity.brain_uuid).map_err(|error| {
            StoreError::Query(format!(
                "invalid brain_uuid metadata '{}': {error}",
                identity.brain_uuid
            ))
        })?;
        if actual != expected {
            return Err(StoreError::Query(format!(
                "brain identity mismatch: configuration expects {expected}, but database {} contains {}. Inspect the database with `nestweaver instance identity --db <path>`; if this database is intentionally correct, bind the config with `nestweaver instance adopt-identity <config> --db <path>`. Otherwise restore or rebuild the expected brain",
                self.db_path
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "<in-memory>".to_string()),
                identity.brain_uuid
            )));
        }
        Ok(identity)
    }

    /// The instance the data in this database was written under, if recorded.
    ///
    /// `None` means a database predating nw-246, or one with no data yet.
    pub fn data_instance_id(&self) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        if self.access_mode == GraphStoreAccessMode::LegacyEngineReadOnly {
            return Self::meta_value_by_scan(&conn, DATA_INSTANCE_ID_META_KEY);
        }
        Self::publication_meta_value_on(&conn, DATA_INSTANCE_ID_META_KEY)
    }

    /// Instance ids actually present in the graph, from the UIDs themselves.
    ///
    /// The backfill path for a database that predates nw-246. Its correct
    /// instance cannot be MINTED the way `brain_uuid` can — the right value is
    /// already baked into thousands of existing UIDs — so it has to be read
    /// back out of them.
    ///
    /// More than one value means the database is ALREADY forked. That is a
    /// damage state, not a question with an answer, so callers must refuse
    /// rather than pick.
    pub fn observed_instance_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let mut found: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        // Repo and Vault are the PRIMARY node kinds whose UIDs carry an
        // instance. Symbols inherit theirs from the owning repo.
        //
        // `Project` also has an `instance_id` column and is deliberately NOT
        // scanned. Projects are DERIVED — `materialize-projects` recreates
        // them from vault notes — so a project left behind under a superseded
        // instance is a stale derived artifact, not evidence that the graph
        // itself is forked. Since nw-286 this function decides RESOLUTION as
        // well as refusal, so widening it would refuse config-less writes on
        // the strength of a regenerable row. The comment used to name Project
        // here while the loop did not scan it; the loop is right.
        for query in [
            "MATCH (r:Repo) RETURN DISTINCT r.instance_id",
            "MATCH (v:Vault) RETURN DISTINCT v.instance_id",
        ] {
            let Ok(rows) = conn.query(query) else {
                continue;
            };
            for row in rows {
                if let Ok(value) = crate::read::extract_string(&row, 0)
                    && !value.trim().is_empty()
                {
                    found.insert(value);
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    /// Record the instance this database's data belongs to, once.
    ///
    /// Mirrors `initialize_publication_identity`: the re-check happens INSIDE
    /// the write transaction, so two concurrent openers cannot each publish a
    /// different instance for the same database. An existing value is never
    /// replaced — it is returned, and a caller proposing a different one is
    /// told rather than silently overridden.
    pub fn ensure_data_instance_id(&self, proposed: &str) -> Result<String, StoreError> {
        let proposed = proposed.trim();
        if proposed.is_empty() {
            return Err(StoreError::Query(
                "refusing to record an empty data instance id".to_string(),
            ));
        }
        // D2: read first. The id is written once per database, so nearly
        // every call finds it, and an unconditional write transaction here
        // collided with whichever gated writer held the single write slot.
        if let Some(existing) = self.data_instance_id()? {
            return Ok(existing);
        }
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION")
            .map_err(|error| StoreError::Query(format!("begin data instance id: {error}")))?;
        let result = (|| match Self::publication_meta_value_on(&conn, DATA_INSTANCE_ID_META_KEY)? {
            Some(existing) => Ok(existing),
            None => {
                Self::create_publication_meta_on(&conn, DATA_INSTANCE_ID_META_KEY, proposed)?;
                Ok(proposed.to_string())
            }
        })();
        match result {
            Ok(value) => {
                self.settle_commit(
                    conn.query("COMMIT")
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                )
                .map_err(|error| StoreError::Query(format!("commit data instance id: {error}")))?;
                Ok(value)
            }
            Err(error) => {
                let _ = conn.query("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Move the recorded identity from a merged-away instance to the surviving
    /// one.
    ///
    /// nw-264. DELIBERATELY DISTINCT from [`Self::ensure_data_instance_id`],
    /// which must keep refusing to replace. That one guards against
    /// *accidental* re-identification — a default changing under a database and
    /// silently renaming its data. A merge is a *deliberate* re-identification,
    /// and before this there was no API that could express one: the whole
    /// workspace had exactly ONE writer of this key and it never replaced, so
    /// `instance merge` rewrote every Repo/Vault/Project UID and left the
    /// record naming the instance it had just merged away. The next config-less
    /// `index` then adopted that name and re-forked the graph the merge healed
    /// — the remedy nw-246's guard prints undid itself.
    ///
    /// Three guards keep it narrow:
    ///
    /// 1. It is a NO-OP unless the record currently equals `from`. A merge
    ///    between two instances neither of which is the recorded one leaves the
    ///    record alone; the write-once discipline still applies to every name
    ///    except the merged-away one.
    /// 2. It REFUSES if `observed_instance_ids` still contains `from`. The
    ///    record must never claim a completion the graph does not show.
    /// 3. It refuses an empty `to`, for the same reason `ensure_data_instance_id`
    ///    does.
    ///
    /// On ordering: the merge has no single enclosing transaction to run inside
    /// — it is a sequence of classified mutations with a final plan probe — so
    /// this is called only where that probe has already reported `Applied`.
    /// Guard 2 is what makes that safe rather than merely conventional: a
    /// half-merged graph still shows `from`, and this refuses.
    ///
    /// Returns `true` when the record was moved.
    pub fn rerecord_data_instance_id(&self, from: &str, to: &str) -> Result<bool, StoreError> {
        let from = from.trim();
        let to = to.trim();
        if to.is_empty() {
            return Err(StoreError::Query(
                "refusing to record an empty data instance id".to_string(),
            ));
        }
        if from == to {
            return Ok(false);
        }
        // Guard 1: only the merged-away name is eligible.
        if self.data_instance_id()?.as_deref() != Some(from) {
            return Ok(false);
        }
        // Guard 2: the graph must already show the merge is done.
        if self
            .observed_instance_ids()?
            .iter()
            .any(|observed| observed == from)
        {
            return Err(StoreError::Query(format!(
                "refusing to re-record the data instance id as {to:?}: rows still \
                 observed under {from:?}, so the merge is not complete"
            )));
        }
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION")
            .map_err(|error| StoreError::Query(format!("begin re-record instance id: {error}")))?;
        // Re-check inside the transaction, exactly as `ensure_data_instance_id`
        // does, so two concurrent mergers cannot both win.
        let result = (|| match Self::publication_meta_value_on(&conn, DATA_INSTANCE_ID_META_KEY)? {
            Some(existing) if existing == from => {
                Self::update_publication_meta_on(&conn, DATA_INSTANCE_ID_META_KEY, to)?;
                Ok(true)
            }
            _ => Ok(false),
        })();
        match result {
            Ok(moved) => {
                self.settle_commit(
                    conn.query("COMMIT")
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                )
                .map_err(|error| {
                    StoreError::Query(format!("commit re-record instance id: {error}"))
                })?;
                Ok(moved)
            }
            Err(error) => {
                let _ = conn.query("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Refuse when an explicitly requested instance disagrees with the one this
    /// database's data was written under.
    ///
    /// Shaped after `assert_brain_uuid`, and refusing for the same reason every
    /// comparable system refuses — PostgreSQL on `system_identifier`, Terraform
    /// on state lineage, Kafka, etcd, Elasticsearch. Naming BOTH values matters:
    /// the operator cannot fix a mismatch they cannot see.
    pub fn assert_data_instance_id(&self, expected: &str) -> Result<(), StoreError> {
        let Some(recorded) = self.data_instance_id()? else {
            return Ok(());
        };
        if recorded == expected.trim() {
            return Ok(());
        }
        Err(StoreError::Query(format!(
            "this database's data was written under instance '{recorded}', but '{}' was \
             requested. Indexing under a different instance would FORK the graph — every \
             repo, vault and project UID embeds the instance, so the same content would \
             appear twice and neither copy would supersede the other.\n\
             Use instance '{recorded}', or migrate the database deliberately with \
             `nestweaver instance merge --from {recorded} --to {}`.",
            expected.trim(),
            expected.trim()
        )))
    }

    fn initialize_publication_identity(
        &self,
        identity: &PublicationIdentity,
    ) -> Result<PublicationIdentity, StoreError> {
        identity.validate()?;
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION")
            .map_err(|error| StoreError::Query(format!("begin publication identity: {error}")))?;
        let result = (|| {
            // Re-check under the write transaction so two openers cannot each
            // publish a different identity for the same legacy database.
            let brain_uuid = Self::publication_meta_value_on(&conn, BRAIN_UUID_META_KEY)?;
            let publication_uuid =
                Self::publication_meta_value_on(&conn, PUBLICATION_UUID_META_KEY)?;
            match (brain_uuid, publication_uuid) {
                (None, None) => {
                    Self::create_publication_meta_on(
                        &conn,
                        BRAIN_UUID_META_KEY,
                        &identity.brain_uuid,
                    )?;
                    Self::create_publication_meta_on(
                        &conn,
                        PUBLICATION_UUID_META_KEY,
                        &identity.publication_uuid,
                    )?;
                    Ok(identity.clone())
                }
                (Some(brain_uuid), Some(publication_uuid)) => {
                    let existing = PublicationIdentity {
                        brain_uuid,
                        publication_uuid,
                    };
                    existing.validate()?;
                    if existing != *identity {
                        Err(StoreError::Query(format!(
                            "refusing to replace existing publication identity {}/{} with {}/{}",
                            existing.brain_uuid,
                            existing.publication_uuid,
                            identity.brain_uuid,
                            identity.publication_uuid
                        )))
                    } else {
                        Ok(existing)
                    }
                }
                (brain_uuid, publication_uuid) => Err(StoreError::Query(format!(
                    "incomplete publication identity: brain_uuid={}, publication_uuid={}; repair or rebuild the database",
                    brain_uuid.is_some(),
                    publication_uuid.is_some()
                ))),
            }
        })();

        match result {
            Ok(identity) => {
                self.settle_commit(
                    conn.query("COMMIT")
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                )
                .map_err(|error| {
                    StoreError::Query(format!("commit publication identity: {error}"))
                })?;
                Ok(identity)
            }
            Err(error) => {
                let _ = conn.query("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Begin an explicit write transaction. All subsequent writes on the
    /// returned connection are grouped into a single transaction until
    /// `commit_transaction` is called, avoiding per-statement WAL flushes.
    pub fn begin_transaction(&self) -> Result<StoreConnection<'_>, StoreError> {
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION")
            .map_err(|e| StoreError::Query(format!("begin transaction: {e}")))?;
        Ok(conn)
    }

    /// Commit the explicit transaction opened by `begin_transaction`.
    pub fn commit_transaction(
        &self,
        conn: &crate::db::StoreConnection<'_>,
    ) -> Result<(), StoreError> {
        let result = conn.query("COMMIT").map(|_| ()).map_err(|e| e.to_string());
        self.settle_commit(result)
    }

    /// Turn a COMMIT result into the caller's answer.
    ///
    pub(crate) fn settle_commit(&self, result: Result<(), String>) -> Result<(), StoreError> {
        result.map_err(|message| {
            self.flag_checkpoint_error(&message);
            StoreError::Query(format!("commit: {message}"))
        })
    }

    fn flag_checkpoint_error(&self, message: &str) {
        if let Some(reason) =
            ReopenReason::from_checkpoint_failure(classify_checkpoint_failure(message))
        {
            self.pending_reopen.flag(reason, message);
        }
    }

    pub fn flag_frozen_wal_pending(&self) {
        self.pending_reopen.flag(
            ReopenReason::FrozenWalPending,
            "a frozen WAL remained on disk across checkpoint probes",
        );
    }

    /// Inspect checkpoint sidecars while native statements are paused briefly.
    pub fn probe_checkpoint_state(&self) -> Option<(bool, u64)> {
        let path = self.db_path.as_deref().filter(|_| self.is_read_write())?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
        let _admission = self
            .db
            .native_admission
            .acquire(Mode::Exclusive, Some(deadline))
            .ok()?;
        let frozen = std::fs::symlink_metadata(path.with_added_extension("wal.checkpoint")).is_ok();
        let bytes = std::fs::metadata(path.with_added_extension("wal"))
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        Some((frozen, bytes))
    }

    /// Whether the handle needs a reopen for recovery to finish.
    pub fn reopen_required(&self) -> bool {
        self.reopen_reason().is_some()
    }

    pub fn reopen_reason(&self) -> Option<ReopenReason> {
        self.pending_reopen.reason()
    }

    pub fn wal_poison_error(&self) -> Option<String> {
        self.pending_reopen
            .first_poison
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn upgrade_snapshot_skip(&self) -> Option<&str> {
        self.upgrade_snapshot_skip.as_deref()
    }

    /// Why the last reopen attempt failed, while the handle is closed and the
    /// reopen is being retried. `None` when the store is open.
    pub fn reopen_failure(&self) -> Option<String> {
        self.db
            .last_reopen_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Close and reopen the engine handle so recovery finishes the checkpoint
    /// the engine deferred behind a committed write.
    ///
    /// Call at a safe point: with no write in flight (the daemon holds its
    /// write gate). Never blocks: if any connection is still open it returns
    /// [`ReopenOutcome::Busy`] and changes nothing. The reopen goes through the
    /// ordinary open funnel, so recovery replays the pending frozen log and the
    /// engine-format check still applies. `authority`, when given, is the
    /// caller's writer lease: closing the old descriptor releases its POSIX
    /// compatibility lock, so it is re-armed before and after the open.
    pub fn reopen_after_deferred_checkpoint(
        &self,
        authority: Option<&DbWriteLease>,
    ) -> Result<ReopenOutcome, StoreError> {
        self.reopen_after_deferred_checkpoint_within(authority, None)
    }

    /// The escalated form of [`Self::reopen_after_deferred_checkpoint`], for
    /// when readers keep a connection open at every non-blocking attempt.
    ///
    /// For at most `max_wait` it holds off NEW connections (they wait in
    /// [`Self::conn`] for the hold-off to end; writer-preferring), so the
    /// connections already open finish and the reopen gets in. It never
    /// blocks longer than that: on timeout the hold-off ends and the answer is
    /// [`ReopenOutcome::Busy`], for the caller to back off and retry. A
    /// connection held for longer than `max_wait` (or a thread that holds one
    /// and asks for a second during the hold-off) delays the reopen by one
    /// bounded window; it cannot deadlock it.
    pub fn reopen_after_deferred_checkpoint_waiting(
        &self,
        authority: Option<&DbWriteLease>,
        max_wait: std::time::Duration,
    ) -> Result<ReopenOutcome, StoreError> {
        self.reopen_after_deferred_checkpoint_within(authority, Some(max_wait))
    }

    fn reopen_after_deferred_checkpoint_within(
        &self,
        authority: Option<&DbWriteLease>,
        max_wait: Option<std::time::Duration>,
    ) -> Result<ReopenOutcome, StoreError> {
        if !self.reopen_required() {
            return Ok(ReopenOutcome::NotNeeded);
        }
        let Some(path) = self.db_path.clone() else {
            // In-memory stores never checkpoint to a file.
            self.pending_reopen.clear();
            return Ok(ReopenOutcome::NotNeeded);
        };
        if self.access_mode != GraphStoreAccessMode::ReadWrite {
            return Ok(ReopenOutcome::NotNeeded);
        }
        let _exclusive = match max_wait {
            None => match self.db.gate.try_write() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(ReopenOutcome::Busy),
                Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            },
            Some(max_wait) => {
                let _hold_off = self.db.hold_off_new_connections();
                let deadline = std::time::Instant::now() + max_wait;
                loop {
                    match self.db.gate.try_write() {
                        Ok(guard) => break guard,
                        Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            if std::time::Instant::now() >= deadline {
                                return Ok(ReopenOutcome::Busy);
                            }
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                    }
                }
            }
        };
        // SAFETY: exclusive guard held; no StoreConnection exists.
        let cell = unsafe { &mut *self.db.cell.get() };
        drop(cell.take());
        let authority = authority.filter(|authority| authority.authorizes(&path));
        if let Some(authority) = authority {
            let _ = authority.rearm_legacy_writer_exclusion();
        }
        // Never let the reopen CREATE a database: a file that disappeared is
        // reported, not replaced with an empty graph.
        let reopened = if matches!(path.try_exists(), Ok(true)) {
            open_lbug_with_recovery(&path, true, authority, hardened_system_config, None)
        } else {
            Err(StoreError::Database(format!(
                "{} is missing; not reopening it",
                path.display()
            )))
        };
        if let Some(authority) = authority {
            let _ = authority.rearm_legacy_writer_exclusion();
        }
        // The old handle cannot be kept while the new one opens (the engine
        // holds the file lock), so a failed attempt leaves the handle closed,
        // the flag set, and the reason recorded; every caller of the reopen
        // (the daemon's loop) retries it.
        let db = match reopened {
            Ok(db) => db,
            Err(error) => {
                *self
                    .db
                    .last_reopen_error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = Some(error.to_string());
                return Err(error);
            }
        };
        *cell = Some(db);
        *self
            .backing_identity
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = backing_file_identity(&path);
        *self
            .db
            .last_reopen_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        self.pending_reopen.clear();
        tracing::info!(
            "store reopened after an interrupted checkpoint: {}",
            path.display()
        );
        Ok(ReopenOutcome::Reopened)
    }

    /// Roll back the explicit transaction opened by [`Self::begin_transaction`].
    ///
    /// Destructive classified mutations call this explicitly so a successful
    /// rollback is affirmative evidence that an error happened before any
    /// durable change. A rollback failure is never treated as proof either way.
    pub fn rollback_transaction(
        &self,
        conn: &crate::db::StoreConnection<'_>,
    ) -> Result<(), StoreError> {
        conn.query("ROLLBACK")
            .map_err(|e| StoreError::Query(format!("rollback: {e}")))?;
        Ok(())
    }

    /// Merge the WAL into the main database file.
    pub fn checkpoint(&self) -> Result<(), StoreError> {
        let conn = self.conn()?;
        conn.query("CHECKPOINT").map_err(|e| {
            let message = e.to_string();
            self.flag_checkpoint_error(&message);
            StoreError::Query(format!("checkpoint: {message}"))
        })?;
        Ok(())
    }

    /// Checkpoint after existing connections finish, excluding new connections
    /// through native checkpoint and connection destruction. `max_wait` bounds
    /// connection drain only; it does not change the native checkpoint timeout.
    ///
    /// Unlike an immediate checkpoint, this tolerates transient background
    /// readers. While waiting it holds neither native admission nor a pending
    /// blocking write lock, so existing transactions can commit, close, or open
    /// another connection. A caller retaining its own connection times out.
    pub fn checkpoint_waiting(&self, max_wait: std::time::Duration) -> Result<(), StoreError> {
        let deadline = std::time::Instant::now()
            .checked_add(max_wait)
            .ok_or_else(|| {
                StoreError::Query("checkpoint connection wait exceeds clock range".into())
            })?;
        let _open = loop {
            match self.db.gate.try_write() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(StoreError::Query(
                            "checkpoint: store connections did not close within the wait budget"
                                .into(),
                        ));
                    }
                    std::thread::sleep(remaining.min(std::time::Duration::from_millis(2)));
                }
            }
        };
        // SAFETY: exclusive handle guard excludes every StoreConnection and
        // reopen. The native connection and result are destroyed before it.
        let db = unsafe { &*self.db.cell.get() }.as_ref().ok_or_else(|| {
            StoreError::Database("cannot checkpoint a store closed for reopen".into())
        })?;
        let _native = self.db.native_admission.acquire(Mode::Exclusive, None)?;
        let conn = lbug::Connection::new(db)?;
        #[cfg(test)]
        self.db
            .native_admission
            .observe(Mode::Exclusive, "checkpoint");
        conn.query("CHECKPOINT").map(|_| ()).map_err(|e| {
            let message = e.to_string();
            self.flag_checkpoint_error(&message);
            StoreError::Query(format!("checkpoint: {message}"))
        })
    }

    /// nw-670 (review H1): remove EVERY REFERENCES_CODE edge, note- and
    /// section-level, in one short transaction by dropping and recreating the
    /// two REL tables with the same DDL [`Self::init_schema`] uses. Deleting
    /// ~39 M edges row by row took hundreds of delete+checkpoint cycles; this
    /// is one metadata change. A crash before the commit leaves the tables as
    /// they were; `init_schema` recreates a missing one on the next open.
    pub fn truncate_references_code_edges(&self) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let outcome = (|| -> Result<(), StoreError> {
            for (table, ddl) in REFERENCES_CODE_TABLES {
                conn.query(&format!("DROP TABLE {table}"))
                    .map_err(|e| StoreError::Query(format!("drop {table}: {e}")))?;
                conn.query(ddl)
                    .map_err(|e| StoreError::Query(format!("recreate {table}: {e}")))?;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => self.commit_transaction(&conn),
            Err(error) => {
                if let Err(rollback) = self.rollback_transaction(&conn) {
                    tracing::warn!(%rollback, "truncate REFERENCES_CODE rollback failed");
                }
                Err(error)
            }
        }
    }

    fn init_schema(&self) -> Result<(), StoreError> {
        let conn = self.conn()?;

        // --- Node tables ---
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Repo(\
                uid STRING, \
                url STRING, \
                indexed_sha STRING, \
                staleness_commits_behind INT64, \
                instance_id STRING, \
                name STRING, \
                root_path STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS File(\
                uid STRING, \
                path STRING, \
                repo_uid STRING, \
                content_hash STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Service(\
                uid STRING, \
                name STRING, \
                repo_uid STRING, \
                summary STRING, \
                summary_hash STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Symbol(\
                uid STRING, \
                name STRING, \
                kind STRING, \
                repo_uid STRING, \
                file_path STRING, \
                start_line INT64, \
                end_line INT64, \
                signature STRING, \
                summary STRING, \
                content_hash STRING, \
                pagerank_score DOUBLE, \
                is_entry_point STRING, \
                entry_point_kind STRING, \
                framework_hint STRING, \
                canonical_id STRING, \
                visibility STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // --- Relationship tables ---
        conn.query("CREATE REL TABLE IF NOT EXISTS REPO_HAS_FILE(FROM Repo TO File)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS FILE_HAS_SYMBOL(FROM File TO Symbol)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS SERVICE_HAS_SYMBOL(FROM Service TO Symbol)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS CALLS(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS USES(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS ACCESSES(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS IMPORTS(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS EXTENDS_SYM(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS IMPLEMENTS_SYM(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS INCLUDES_SYM(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS MEMBER_OF(\
                FROM Symbol TO Symbol, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS CROSS_REPO_LINK(\
                FROM Symbol TO Symbol, confidence FLOAT, link_type STRING, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // ── Brain extension: markdown nodes (walking skeleton) ──────────────
        //
        // Vault is the peer of Repo; Note is the peer of File. Headings,
        // Sections, Tags, and cross-reference edges (WIKILINK, TAGGED_WITH,
        // REFERENCES_CODE, ...) will arrive in later phases — this is the
        // minimum needed to round-trip a flat Note through the store.

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Vault(\
                uid STRING, \
                name STRING, \
                root_path STRING, \
                instance_id STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Note(\
                uid STRING, \
                vault_uid STRING, \
                file_path STRING, \
                title STRING, \
                note_kind STRING, \
                word_count INT64, \
                content_hash STRING, \
                frontmatter STRING, \
                frontmatter_raw STRING, \
                created_at STRING, \
                modified_at STRING, \
                pagerank_score DOUBLE, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS VAULT_HAS_NOTE(FROM Vault TO Note)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        // ── Brain extension: outline (Heading + Section) ────────────────────

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Heading(\
                uid STRING, \
                note_uid STRING, \
                level INT64, \
                text STRING, \
                slug STRING, \
                start_line INT64, \
                end_line INT64, \
                content_hash STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Section(\
                uid STRING, \
                note_uid STRING, \
                heading_uid STRING, \
                start_line INT64, \
                end_line INT64, \
                text_hash STRING, \
                text_content STRING, \
                word_count INT64, \
                pagerank_score DOUBLE, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS NOTE_HAS_HEADING(FROM Note TO Heading)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS NOTE_HAS_SECTION(FROM Note TO Section)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS HEADING_HAS_SECTION(FROM Heading TO Section)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS HEADING_PARENT(FROM Heading TO Heading)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        // ── Brain extension: cross-reference (wikilinks + tags + project) ───

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Tag(\
                uid STRING, \
                vault_uid STRING, \
                name STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Project(\
                uid STRING, \
                name STRING, \
                summary STRING, \
                instance_id STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // LadybugDB requires one REL TABLE per (FROM, TO) pair. The logical
        // `WIKILINK` edge therefore splits across two tables based on the
        // target kind (Note vs Heading).
        conn.query(
            "CREATE REL TABLE IF NOT EXISTS WIKILINK_TO_NOTE(\
                FROM Section TO Note, confidence FLOAT, display STRING, target STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS WIKILINK_TO_HEADING(\
                FROM Section TO Heading, confidence FLOAT, display STRING, target STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // ── F11 memory-bank: typed Note→Note relationships ─────────────────
        // Explicit, semantically-typed knowledge edges derived from frontmatter
        // keys and heading-grouped wikilinks. Map to PROV-O / SKOS vocab:
        // SUPERSEDES→prov:wasRevisionOf, DEPENDS_ON→prov:wasInformedBy,
        // CAUSED_BY→prov:wasDerivedFrom, RELATES_TO→skos:related.
        conn.query(
            "CREATE REL TABLE IF NOT EXISTS SUPERSEDES(\
                FROM Note TO Note, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;
        conn.query(
            "CREATE REL TABLE IF NOT EXISTS DEPENDS_ON(\
                FROM Note TO Note, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;
        conn.query(
            "CREATE REL TABLE IF NOT EXISTS CAUSED_BY(\
                FROM Note TO Note, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;
        conn.query(
            "CREATE REL TABLE IF NOT EXISTS RELATES_TO(\
                FROM Note TO Note, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS NOTE_TAGGED_WITH(FROM Note TO Tag)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query("CREATE REL TABLE IF NOT EXISTS SECTION_TAGGED_WITH(FROM Section TO Tag)")
            .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS PROJECT_INCLUDES_NOTE(\
                FROM Project TO Note, confidence FLOAT)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS PROJECT_INCLUDES_SYMBOL(\
                FROM Project TO Symbol, confidence FLOAT)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // nw-678: project code membership as Project -> Repo. Repo nodes
        // survive every re-index (only files and symbols are replaced), so
        // unlike the per-symbol PROJECT_INCLUDES_SYMBOL fan-out — dropped by
        // every symbol DETACH DELETE and never re-materialized — membership
        // cannot decay. A project's member symbols are those whose
        // `repo_uid` is a member repo, computed when read.
        conn.query(
            "CREATE REL TABLE IF NOT EXISTS PROJECT_INCLUDES_REPO(\
                FROM Project TO Repo, confidence FLOAT)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS PROJECT_HAS_COMPONENT(\
                FROM Project TO Project, confidence FLOAT)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS PROJECT_HAS_PARENT(\
                FROM Project TO Project, confidence FLOAT)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // ── Brain extension: cross-domain (notes ↔ code) ────────────────────
        // The architectural keystone — bridges that make PPR rank a doc
        // section and a code symbol on the same axis when a user query
        // matches either.

        for (_, ddl) in REFERENCES_CODE_TABLES {
            conn.query(ddl)
                .map_err(|e| StoreError::Query(e.to_string()))?;
        }

        // ── Contract extension (F2-core): API contract graph ────────────────
        //
        // A Contract is one HTTP route / gRPC method / GraphQL operation, derived
        // from a spec file (declared) or a framework handler (code-derived).
        // IMPLEMENTS_CONTRACT links a handler Symbol to the Contract it serves;
        // confidence records match quality (1.0 exact, 0.8 base-path-inferred).
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Contract(\
                uid STRING, \
                kind STRING, \
                verb STRING, \
                path STRING, \
                operation_id STRING, \
                repo_uid STRING, \
                source_path STRING, \
                confidence FLOAT, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        conn.query(
            "CREATE REL TABLE IF NOT EXISTS IMPLEMENTS_CONTRACT(\
                FROM Symbol TO Contract, confidence FLOAT, evidence STRING)",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // Regex v3 stores postings in disposable per-scope Tantivy shards.
        // Fresh graphs intentionally create no graph-resident posting tables;
        // older tables may remain until the mandatory fresh-reindex cutover.

        // ── Unresolved wikilink table (broken-links) ────────────────────────
        // A `[[Target]]` whose text matches no note in the vault produces NO
        // WIKILINK_TO_NOTE edge (there is nothing to point at), so the
        // edge-based broken-link query can never surface it. We record each
        // genuinely-unresolved wikilink here so `broken_wikilinks` (and thus
        // brain_broken_links / doc-stats / memory lint) reports it as broken.
        // `uid` is derived from (source_section_uid, wikilink_text) so a
        // re-index of the same note replaces rather than duplicates.
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS UnresolvedWikilink(\
                uid STRING, \
                source_note_uid STRING, \
                source_path STRING, \
                source_title STRING, \
                wikilink_text STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // ── DB-level metadata (key/value singletons) ────────────────────────
        // Used to persist configuration that applies to the whole database,
        // e.g. which embedding model was used to generate stored vectors and
        // the expected vector dimension. One node per logical key; the upsert
        // pattern (DETACH DELETE + CREATE) keeps it idempotent.
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Meta(\
                key STRING, \
                value STRING, \
                PRIMARY KEY(key))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // Graph-owned regex consistency boundary. Mutations coalesce one
        // outbox row per source scope in the same transaction as searchable
        // graph changes; Tantivy acknowledgement happens only after its shard
        // generation is durable and validated.
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS RegexScopeState(\
                uid STRING, \
                desired_epoch INT64, \
                acknowledged_epoch INT64, \
                candidate_count INT64, \
                candidate_digest STRING, \
                tombstone BOOL, \
                last_error STRING, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS RegexScopeOutbox(\
                uid STRING, \
                desired_epoch INT64, \
                PRIMARY KEY(uid))",
        )
        .map_err(|e| StoreError::Query(e.to_string()))?;

        // Additive column migrations run LAST, after every `CREATE TABLE`
        // above, so no migration can name a table that does not exist yet.
        Self::apply_column_migrations(&conn)?;

        // The engine-format marker is NOT written here: only a create records
        // it (`open_lbug_with_recovery`), so no open can adopt a database.
        if self.db_path.is_none() {
            Self::ensure_engine_format_marker_on(&conn)?;
        }

        Ok(())
    }

    /// Record, inside the database, which string-hash format built it. See
    /// [`crate::engine_format`]. Idempotent: an existing current marker is left
    /// alone; a different one is refused rather than overwritten.
    fn ensure_engine_format_marker_on(
        conn: &crate::db::StoreConnection<'_>,
    ) -> Result<(), StoreError> {
        use crate::engine_format::{ENGINE_FORMAT_META_KEY, ENGINE_FORMAT_VALUE};
        match Self::publication_meta_value_on(conn, ENGINE_FORMAT_META_KEY)? {
            Some(value) if value == ENGINE_FORMAT_VALUE => Ok(()),
            Some(value) => Err(StoreError::Query(format!(
                "database records engine format {value:?} under {ENGINE_FORMAT_META_KEY}, \
                 expected {ENGINE_FORMAT_VALUE:?}; refusing to overwrite it"
            ))),
            None => {
                Self::create_publication_meta_on(conn, ENGINE_FORMAT_META_KEY, ENGINE_FORMAT_VALUE)
            }
        }
    }

    /// The engine-format marker, read by a FULL SCAN of `Meta`.
    ///
    /// A primary-key lookup (`MATCH (m:Meta {key: $key})`) goes through the
    /// engine's hash index, which is exactly the structure whose hash changed
    /// in LadybugDB 0.21. Every read of a database that may predate that change
    /// scans instead; `Meta` holds a handful of rows.
    fn meta_value_by_scan(
        conn: &crate::db::StoreConnection<'_>,
        key: &str,
    ) -> Result<Option<String>, StoreError> {
        let rows = conn
            .query("MATCH (m:Meta) RETURN m.key, m.value")
            .map_err(|error| StoreError::Query(format!("scan Meta: {error}")))?;
        for row in rows {
            if crate::read::extract_string(&row, 0)? == key {
                return crate::read::extract_string(&row, 1).map(Some);
            }
        }
        Ok(None)
    }

    /// Apply every declared additive column migration, reporting anything that
    /// is not "the column is already there".
    ///
    /// The form this replaces was `let _ = conn.query("ALTER TABLE ...")` at 24
    /// sites: the result was discarded, so a migration that never ran was
    /// indistinguishable from one that succeeded. That went unnoticed for two
    /// releases because every column these add was ALSO in the neighbouring
    /// `CREATE TABLE`, so only an *upgraded* database could tell the difference
    /// — and no test ever opened one.
    ///
    /// Failing the open is deliberate. The alternative, which 8.0.1 shipped, is
    /// that the open succeeds and the next read dies on "Binder exception:
    /// Cannot find property visibility for s" — an error naming neither the
    /// migration nor the database that needs one.
    fn apply_column_migrations(conn: &crate::db::StoreConnection<'_>) -> Result<(), StoreError> {
        Self::apply_migrations(conn, COLUMN_MIGRATIONS.iter())
    }

    /// Apply a chosen subset. Failures are COLLECTED, never short-circuited: a
    /// migration that cannot run must not stop the ones after it from running,
    /// or one absent table would withhold every column behind it.
    fn apply_migrations<'a>(
        conn: &crate::db::StoreConnection<'_>,
        migrations: impl Iterator<Item = &'a ColumnMigration>,
    ) -> Result<(), StoreError> {
        let mut failures = Vec::new();
        for migration in migrations {
            if let Err(error) = conn.query(&migration.ddl()) {
                let message = error.to_string();
                if is_column_already_present(&message) {
                    continue;
                }
                failures.push(format!(
                    "{}.{} ({message})",
                    migration.table, migration.column
                ));
            }
        }
        if failures.is_empty() {
            return Ok(());
        }
        Err(StoreError::Query(format!(
            "schema migration failed for {} column(s): {}. This database is a \
             version behind and could not be upgraded in place; reads that need \
             these columns would fail with an unattributable binder error.",
            failures.len(),
            failures.join("; ")
        )))
    }

    /// Which declared migration columns this database does not have yet.
    ///
    /// Answerable over a READ-ONLY connection — `TABLE_INFO` is a catalog read
    /// — which is the entire point. `open_read_only` cannot run DDL, so it has
    /// to be able to detect that it needs the writer lock without first taking
    /// it (briefly grabbing the write lock on every read open would race the
    /// daemon or watcher that legitimately owns it).
    ///
    /// A table `TABLE_INFO` cannot resolve is NOT reported as missing columns:
    /// it does not exist yet, so `init_schema` will `CREATE` it with the column
    /// already in place and there is nothing to migrate.
    fn missing_migration_columns(
        conn: &crate::db::StoreConnection<'_>,
    ) -> Vec<&'static ColumnMigration> {
        let mut columns_by_table: HashMap<&'static str, Option<Vec<String>>> = HashMap::new();
        let mut missing = Vec::new();
        for migration in COLUMN_MIGRATIONS {
            let known = columns_by_table
                .entry(migration.table)
                .or_insert_with(|| Self::table_columns(conn, migration.table));
            if let Some(known) = known
                && !known.iter().any(|column| column == migration.column)
            {
                missing.push(migration);
            }
        }
        missing
    }

    /// Column names of `table`, or `None` when the table does not exist.
    fn table_columns(conn: &crate::db::StoreConnection<'_>, table: &str) -> Option<Vec<String>> {
        let rows = conn
            .query(&format!("CALL TABLE_INFO('{table}') RETURN *"))
            .ok()?;
        let mut names = Vec::new();
        for row in rows {
            // TABLE_INFO yields (property id, name, type, default, is primary key).
            if let Ok(name) = crate::read::extract_string(&row, 1) {
                names.push(name);
            }
        }
        Some(names)
    }

    /// Bring an out-of-date database up to the current schema before a
    /// read-only open, or explain why it could not be.
    ///
    /// Best-effort by construction: if another process holds canonical writer authority we
    /// cannot migrate, and must not fail the read — that process is normally a
    /// current-version daemon which has already migrated, and the reopen below
    /// will simply see the columns. What we must NOT do is stay silent when the
    /// columns really are absent, which is exactly how 8.0.1 shipped.
    fn migrate_for_read_only(
        path: &Path,
        authority: Option<&DbWriteLease>,
    ) -> Result<(), StoreError> {
        if let Some(authority) = authority {
            Self::require_matching_authority(path, authority)?;
        }
        let acquired = if authority.is_none() {
            Some(acquire_db_write_lease(path).map_err(|error| match error {
                WriteLeaseError::Held => StoreError::Query(format!(
                    "canonical writer authority for {} is held by another operation",
                    path.display()
                )),
                WriteLeaseError::Unavailable(error) => StoreError::Query(format!(
                    "canonical writer authority for {} is unavailable: {error}",
                    path.display()
                )),
            })?)
        } else {
            None
        };
        let authority = authority
            .or(acquired.as_ref())
            .expect("provided or acquired writer authority");
        // `read_write: false` even though this open IS write-capable. Schema
        // DDL is authorized by the borrowed lease above, but a read-only
        // convenience open must never turn into WAL/checkpoint recovery. An
        // orphaned WAL here is reported, not moved.
        let db = open_lbug_with_recovery(
            path,
            false,
            Some(authority),
            hardened_system_config,
            Some(&mut None),
        )?;
        let conn = crate::db::StoreConnection::unguarded(lbug::Connection::new(&db)?);
        // Only what is actually missing, re-derived under the writer so the
        // decision is made against the schema we are about to change rather
        // than the one a read-only connection saw a moment ago. Reporting a
        // failure for a migration this database never needed would make the
        // warning below say something untrue.
        let missing = Self::missing_migration_columns(&conn);
        let migrated = Self::apply_migrations(&conn, missing.into_iter());
        drop(conn);
        drop(db);
        // lbug's descriptor close releases process-wide POSIX locks on this
        // inode. Restore the exact authority before returning it to a caller;
        // if a legacy writer entered the gap, fail instead of continuing with
        // a canonical lease that no longer excludes it.
        authority
            .rearm_legacy_writer_exclusion()
            .map_err(|error| Self::write_authority_error(path, error))?;
        migrated
    }

    fn rearm_borrowed_authority(
        path: &Path,
        authority: Option<&DbWriteLease>,
    ) -> Result<(), StoreError> {
        let Some(authority) = authority else {
            return Ok(());
        };
        Self::require_matching_authority(path, authority)?;
        authority
            .rearm_legacy_writer_exclusion()
            .map_err(|error| Self::write_authority_error(path, error))
    }

    fn write_authority_error(path: &Path, error: WriteLeaseError) -> StoreError {
        match error {
            WriteLeaseError::Held => StoreError::Query(format!(
                "legacy writer exclusion for {} was lost to another process",
                path.display()
            )),
            WriteLeaseError::Unavailable(error) => StoreError::Query(format!(
                "could not restore legacy writer exclusion for {}: {error}",
                path.display()
            )),
        }
    }

    fn require_matching_authority(path: &Path, authority: &DbWriteLease) -> Result<(), StoreError> {
        if authority.authorizes(path) {
            Ok(())
        } else {
            Err(StoreError::Query(format!(
                "writer authority does not cover database {}",
                path.display()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Manual nw-043 qualification using one process and the production
    /// GraphStore open/read path. The two databases deliberately share the
    /// schema while carrying disjoint repository identities.
    #[test]
    #[ignore = "manual 2000 alternating durable GraphStore opens"]
    fn alternating_graphstore_opens_preserve_repository_identity_soak() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [dir.path().join("left.lbug"), dir.path().join("right.lbug")];
        let identities = ["left", "right"];
        for (path, name) in paths.iter().zip(identities) {
            let store = GraphStore::open_or_create(path).unwrap();
            store
                .insert_repo(&nestweaver_schema::Repo {
                    uid: nestweaver_schema::repo_uid("nw043", &format!("file:///{name}")),
                    url: format!("file:///{name}"),
                    indexed_sha: format!("sha-{name}"),
                    staleness_commits_behind: 0,
                    instance_id: "nw043".into(),
                    name: Some(name.into()),
                    root_path: Some(dir.path().join(name).display().to_string()),
                })
                .unwrap();
        }
        let started = std::time::Instant::now();
        for iteration in 0..2000 {
            let index = iteration % 2;
            let store = GraphStore::open(&paths[index]).unwrap();
            let repos = store.list_repos(None).unwrap();
            assert_eq!(repos.len(), 1, "iteration {iteration}: {repos:?}");
            assert_eq!(
                repos[0].name.as_deref(),
                Some(identities[index]),
                "cross-open identity contamination at iteration {iteration}: {repos:?}"
            );
            assert_eq!(repos[0].url, format!("file:///{}", identities[index]));
            assert_eq!(repos[0].indexed_sha, format!("sha-{}", identities[index]));
        }
        eprintln!(
            "nw043: 2000 alternating opens, zero wrong identities, {:.3}s",
            started.elapsed().as_secs_f64()
        );
    }

    /// Companion pressure mode for nw-043's 2000-open serial qualification.
    /// Two workers alternate private same-schema DB pairs in one process;
    /// counts are 200 parallel opens total, not 2000 iterations of the old
    /// hybrid server campaign and not a claim of universal native isolation.
    #[test]
    #[ignore = "manual two-worker 200 alternating durable GraphStore opens"]
    fn parallel_alternating_graphstore_opens_preserve_repository_identity_soak() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixtures = Vec::new();
        for worker in 0..2 {
            let mut pair = Vec::new();
            for side in ["left", "right"] {
                let name = format!("worker-{worker}-{side}");
                let path = dir.path().join(format!("{name}.lbug"));
                let url = format!("file:///{name}");
                let uid = nestweaver_schema::repo_uid("nw043-parallel", &url);
                let sha = format!("sha-{name}");
                let store = GraphStore::open_or_create(&path).unwrap();
                store
                    .insert_repo(&nestweaver_schema::Repo {
                        uid: uid.clone(),
                        url: url.clone(),
                        indexed_sha: sha.clone(),
                        staleness_commits_behind: 0,
                        instance_id: "nw043-parallel".into(),
                        name: Some(name.clone()),
                        root_path: Some(dir.path().join(&name).display().to_string()),
                    })
                    .unwrap();
                pair.push((path, uid, name, url, sha));
            }
            fixtures.push(pair);
        }
        let ready = std::sync::Barrier::new(2);
        let active = std::sync::atomic::AtomicUsize::new(0);
        let peak = std::sync::atomic::AtomicUsize::new(0);
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            for pair in &fixtures {
                let ready = &ready;
                let active = &active;
                let peak = &peak;
                scope.spawn(move || {
                    ready.wait();
                    for iteration in 0..100 {
                        let (path, uid, name, url, sha) = &pair[iteration % 2];
                        let concurrent =
                            active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        peak.fetch_max(concurrent, std::sync::atomic::Ordering::SeqCst);
                        let store = GraphStore::open(path).unwrap();
                        let repos = store.list_repos(None).unwrap();
                        assert_eq!(repos.len(), 1, "{name} iteration {iteration}: {repos:?}");
                        assert_eq!(&repos[0].uid, uid, "{name} iteration {iteration}");
                        assert_eq!(repos[0].name.as_deref(), Some(name.as_str()));
                        assert_eq!(&repos[0].url, url);
                        assert_eq!(&repos[0].indexed_sha, sha);
                        drop(store);
                        active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the pressure mode must actually overlap open/read requests"
        );
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
        eprintln!(
            "nw043: 2 workers x 100 alternating opens = 200 parallel opens, peak concurrent requests 2, zero wrong identities, {:.3}s",
            started.elapsed().as_secs_f64()
        );
    }

    /// nw-718: mutate a real lazy hash-slot chain, leaving every load-time
    /// header/PIP intact. This is deliberately opt-in and touches scratch only.
    #[test]
    #[ignore = "manual targeted lazy primary-key corruption qualification"]
    fn lazy_primary_key_overflow_corruption_is_reported_after_a_healthy_open() {
        use std::io::{Seek, SeekFrom, Write};
        let scratch = tempfile::tempdir().unwrap();
        let root = std::env::var_os("NESTWEAVER_718_FIXTURE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| scratch.path().to_path_buf());
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("lazy-pk.lbug");
        assert!(!path.exists(), "fixture requires a fresh scratch database");
        let store = GraphStore::open_or_create(&path).unwrap();
        store.ensure_data_instance_id("nw718").unwrap();
        let repo_uid = nestweaver_schema::repo_uid("nw718", "file:///nw718");
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: repo_uid.clone(),
                url: "file:///nw718".into(),
                indexed_sha: "fixture".into(),
                staleness_commits_behind: 0,
                instance_id: "nw718".into(),
                name: Some("nw718".into()),
                root_path: Some(root.display().to_string()),
            })
            .unwrap();
        let symbols: Vec<_> = (0..10000)
            .map(|index| {
                // Twelve bytes fit inline in native string_t and can be identified
                // without interpreting unrelated string overflow/column pages.
                let mut symbol =
                    super::wal_recovery_arm_tests::bulk_copy_symbol(&format!("sym:{index:08}"));
                symbol.repo_uid = repo_uid.clone();
                symbol
            })
            .collect();
        store.batch_insert_symbols(&symbols).unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: "file:nw718:src/a.ts".into(),
                path: "src/a.ts".into(),
                repo_uid: repo_uid.clone(),
                content_hash: "fixture".into(),
            })
            .unwrap();
        let repo = store.list_repos(None).unwrap().remove(0);
        assert!(
            !store.repo_index_incomplete(&repo).unwrap(),
            "the CLI control must pass repository-completeness admission"
        );
        store.checkpoint().unwrap();
        let entries: Vec<_> = store.conn().unwrap().query(
            "CALL storage_info('Symbol') RETURN table_type, data_type, start_page_idx, num_pages"
        ).unwrap().collect();
        let mut groups: Vec<(Vec<u64>, Vec<u64>)> = Vec::new();
        let mut group = (Vec::new(), Vec::new());
        for entry in entries {
            let (
                lbug::Value::String(table),
                lbug::Value::String(component),
                lbug::Value::Int64(start),
                lbug::Value::Int64(count),
            ) = (&entry[0], &entry[1], &entry[2], &entry[3])
            else {
                continue;
            };
            if table != "INDEX" {
                continue;
            }
            if component.ends_with(":primary_slots") {
                if !group.1.is_empty() {
                    groups.push(std::mem::take(&mut group));
                }
                group.0.extend((*start as u64)..((*start + *count) as u64));
            } else if component.ends_with(":overflow_slots") {
                group.1.extend((*start as u64)..((*start + *count) as u64));
            }
        }
        if !group.1.is_empty() {
            groups.push(group);
        }
        let bytes = std::fs::read(&path).unwrap();
        let u64_at =
            |offset: usize| u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let inline_key = |slot: usize| -> Option<String> {
            let valid = u32::from_le_bytes(bytes[slot + 20..slot + 24].try_into().unwrap());
            (0..9)
                .filter(|entry| valid & (1 << entry) != 0)
                .find_map(|entry| {
                    let offset = slot + 32 + entry * 24;
                    let len = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
                    if len != 12 {
                        return None;
                    }
                    let key = std::str::from_utf8(&bytes[offset + 4..offset + 16]).ok()?;
                    key.starts_with("sym:").then(|| key.to_string())
                })
        };
        let mut selected = None;
        'groups: for (primary, overflow) in groups {
            for page in primary {
                for slot in 0..16 {
                    let offset = page as usize * 4096 + slot * 256;
                    if offset + 256 > bytes.len() {
                        continue;
                    }
                    let next = u64_at(offset + 24);
                    if next == u64::MAX || next as usize / 16 >= overflow.len() {
                        continue;
                    }
                    let chained =
                        overflow[next as usize / 16] as usize * 4096 + next as usize % 16 * 256;
                    if chained + 256 > bytes.len() {
                        continue;
                    }
                    if let (Some(caller), Some(target)) = (inline_key(offset), inline_key(chained))
                    {
                        selected = Some((offset + 24, next, caller, target));
                        break 'groups;
                    }
                }
            }
        }
        let (offset, old_next, caller, target) =
            selected.expect("fixture must locate an actual chained Symbol primary-key slot");
        assert_ne!(caller, target);
        assert_eq!(store.lookup_symbol(&target).unwrap().uid, target);
        store
            .insert_edge(&nestweaver_schema::ResolvedEdge {
                source_uid: caller.clone(),
                target_uid: target.clone(),
                edge_type: nestweaver_schema::EdgeType::Calls,
                confidence: 1.0,
                link_type: None,
                evidence: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            store.impact(&target, 1, 0.0).unwrap().len(),
            1,
            "healthy control must contain a genuine caller, not a valid empty result"
        );
        store.checkpoint().unwrap();
        drop(store);
        std::fs::copy(&path, root.join("pristine.lbug")).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            u64::from_le_bytes(before[offset..offset + 8].try_into().unwrap()),
            old_next,
            "checkpoint must not move the selected slot before mutation"
        );
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(&(u64::MAX - 1).to_le_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let graph = GraphStore::open(&path)
            .expect("slot payload corruption must leave load-time metadata and open healthy");
        assert_eq!(
            graph.list_repos(None).unwrap().len(),
            1,
            "unrelated metadata reads remain healthy before the lazy lookup"
        );
        let error = graph
            .lookup_symbol(&target)
            .expect_err("an existing overflow-resident UID must not silently disappear");
        let message = error.to_string();
        assert!(
            message.contains("DiskArray") && message.contains("corrupt"),
            "{message}"
        );
        assert!(!matches!(error, crate::StoreError::NotFound));
        drop(graph);
        let receipt = serde_json::json!({
            "database": path, "target_uid": target, "caller_uid": caller,
            "mutated_offset": offset, "changed_bytes": 8,
            "old_overflow_slot": old_next, "new_overflow_slot": u64::MAX - 1,
            "healthy_impact_callers": 1, "open_after_mutation": "healthy",
            "metadata_after_mutation": "healthy", "lazy_lookup_error": message,
        });
        std::fs::write(
            root.join("receipt.json"),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();
        eprintln!("nw718 targeted lazy-PK fixture: {}", root.display());
    }

    #[test]
    fn native_guard_preserves_multistatement_queries_and_releases_before_rows() {
        let store = GraphStore::in_memory().unwrap();
        let conn = store.conn().unwrap();
        conn.query("CREATE (:Meta {key: 'guard_a', value: 'one'}); CREATE (:Meta {key: 'guard_b', value: 'two'});").unwrap();
        assert!(store.db.native_admission.is_idle());
        let mut rows = conn
            .query("MATCH (m:Meta) WHERE m.key STARTS WITH 'guard_' RETURN m.key ORDER BY m.key")
            .unwrap();
        assert!(
            store.db.native_admission.is_idle(),
            "returned rows retain no admission"
        );
        let mut prepared = conn
            .prepare("MATCH (m:Meta) WHERE m.key = $key RETURN m.value")
            .unwrap();
        assert!(
            !prepared.exclusive,
            "verified read execution remains shared"
        );
        let nested = store.conn().unwrap();
        let mut nested_rows = conn
            .execute(
                &mut prepared,
                vec![("key", lbug::Value::String("guard_b".into()))],
            )
            .unwrap();
        assert!(nested_rows.next().is_some());
        assert!(store.db.native_admission.is_idle());
        // Retain both connections, statement, and materialized results while a
        // following mutation enters. A connection-lifetime gate deadlocks here.
        nested
            .query("CREATE (:Meta {key: 'guard_c', value: 'three'})")
            .unwrap();
        assert!(rows.next().is_some());
        assert!(rows.next().is_some());
        assert!(rows.next().is_none());
        for control in ["COMMIT", "CHECKPOINT", "BEGIN TRANSACTION", "ROLLBACK"] {
            assert!(statement_controls_transaction(control));
        }
    }

    #[test]
    fn scoped_native_timers_restore_configured_timeout_on_success_and_unwind() {
        use std::time::{Duration, Instant};
        fn assert_sync<T: Sync>() {}
        assert_sync::<StoreConnection<'_>>();
        let store = GraphStore::in_memory().unwrap();
        let conn = store
            .with_read_deadline(Instant::now() + Duration::from_secs(1), || store.conn())
            .unwrap();
        assert_eq!(
            conn.configured_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "construction does not persist a scoped timer"
        );
        conn.set_query_timeout(5000);
        store.with_read_deadline(Instant::now() + Duration::from_secs(1), || {
            let mut statement = conn.prepare("MATCH (m:Meta) RETURN m.key").unwrap();
            assert_eq!(
                conn.configured_timeout_ms
                    .load(std::sync::atomic::Ordering::Relaxed),
                5000
            );
            let mut rows = conn.execute(&mut statement, vec![]).unwrap();
            let _ = rows.next();
            assert_eq!(
                conn.configured_timeout_ms
                    .load(std::sync::atomic::Ordering::Relaxed),
                5000
            );
        });
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.with_read_deadline(Instant::now() + Duration::from_secs(1), || {
                let _native = conn
                    .admit_native(Mode::Exclusive, true, false, "query")
                    .unwrap();
                assert!(
                    conn.native_timeout_ms
                        .load(std::sync::atomic::Ordering::Relaxed)
                        <= 1000
                );
                panic!("exercise scoped timer unwind");
            });
        }));
        assert!(unwind.is_err());
        assert_eq!(
            conn.configured_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            5000
        );
        assert!(store.db.native_admission.is_idle());
        assert_eq!(
            conn.native_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            5000
        );
        std::thread::scope(|scope| {
            let held = conn
                .native_call
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (sent, received) = std::sync::mpsc::channel();
            let conn = &conn;
            let store = &store;
            let worker = scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(30);
                let outcome = store.with_read_deadline(deadline, || {
                    let result = conn.query("MATCH (m:Meta) RETURN m.key");
                    GraphStore::check_read_deadline()?;
                    result.map(|_| ()).map_err(StoreError::from)
                });
                let _ = sent.send(outcome);
            });
            let outcome = received.recv_timeout(Duration::from_secs(2));
            drop(held);
            worker.join().unwrap();
            assert!(matches!(
                outcome,
                Ok(Err(StoreError::Cancelled(crate::CancelReason::Timeout)))
            ));
        });
        conn.query("CREATE (:Meta {key: 'timer_after_scope', value: 'ok'})")
            .unwrap();
        conn.set_query_timeout(0);
        assert_eq!(
            conn.configured_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn native_admission_expiry_can_be_preserved_by_typed_scoped_stage() {
        let store = std::sync::Arc::new(GraphStore::in_memory().unwrap());
        let exclusive = store
            .db
            .native_admission
            .acquire(Mode::Exclusive, None)
            .unwrap();
        let worker_store = std::sync::Arc::clone(&store);
        let (outcome, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let conn = worker_store.conn().unwrap();
            let result = worker_store.with_read_deadline(
                std::time::Instant::now() + std::time::Duration::from_millis(30),
                || {
                    let native = conn
                        .query("MATCH (s:Symbol) WHERE s.repo_uid = 'repo:fixture' RETURN s.uid")
                        .map(|_| ())
                        .map_err(StoreError::from);
                    GraphStore::check_read_deadline()?;
                    native
                },
            );
            let _ = outcome.send(result);
            drop(conn); // Cleanup waits without any read deadline.
        });
        let outcome = received.recv_timeout(std::time::Duration::from_secs(2));
        drop(exclusive);
        let joined = worker.join();
        assert!(matches!(
            outcome.unwrap(),
            Err(StoreError::Cancelled(crate::CancelReason::Timeout))
        ));
        joined.unwrap();
        assert!(
            store
                .lookup_symbols_by_repo("repo:fixture")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn backup_checkpoint_waits_for_transaction_cleanup_and_preserves_data() {
        let directory = tempfile::tempdir().unwrap();
        let store = GraphStore::create(&directory.path().join("waiting.lbug")).unwrap();
        std::thread::scope(|scope| {
            let transaction = store.conn().unwrap();
            transaction.query("BEGIN TRANSACTION").unwrap();
            transaction
                .query("CREATE (:Meta {key: 'waiting_commit', value: 'saved'})")
                .unwrap();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (finished_tx, finished_rx) = std::sync::mpsc::channel();
            let store_ref = &store;
            let worker = scope.spawn(move || {
                started_tx.send(()).unwrap();
                let result = store_ref.checkpoint_waiting(std::time::Duration::from_secs(2));
                finished_tx.send(()).unwrap();
                result
            });
            started_rx.recv().unwrap();
            assert!(matches!(
                finished_rx.recv_timeout(std::time::Duration::from_millis(20)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            // Immediate checkpoints still refuse; waiting must leave native
            // admission available for this transaction's commit and cleanup.
            assert!(store.checkpoint().is_err());
            transaction.query("COMMIT").unwrap();
            drop(transaction);
            worker.join().unwrap().unwrap();
        });
        drop(store);
        let reopened = GraphStore::open(&directory.path().join("waiting.lbug")).unwrap();
        let conn = reopened.conn().unwrap();
        let rows = conn
            .query("MATCH (m:Meta {key: 'waiting_commit'}) RETURN m.value")
            .unwrap();
        assert_eq!(rows.count(), 1);
    }

    #[test]
    fn backup_checkpoint_excludes_new_connections_until_native_cleanup() {
        let store = GraphStore::in_memory().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let observer =
            store
                .db
                .native_admission
                .set_observer(std::sync::Arc::new(move |_, operation| {
                    if operation == "checkpoint" {
                        entered_tx.send(()).unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(2))
                            .unwrap();
                    }
                }));
        std::thread::scope(|scope| {
            let checkpoint =
                scope.spawn(|| store.checkpoint_waiting(std::time::Duration::from_secs(1)));
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let (opened_tx, opened_rx) = std::sync::mpsc::channel();
            let store_ref = &store;
            let reader = scope.spawn(move || {
                let conn = store_ref.conn().unwrap();
                opened_tx.send(()).unwrap();
                conn.query("RETURN 1").unwrap();
            });
            let opened_early = opened_rx.recv_timeout(std::time::Duration::from_millis(20));
            release_tx.send(()).unwrap();
            assert!(matches!(
                opened_early,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            checkpoint.join().unwrap().unwrap();
            opened_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            reader.join().unwrap();
        });
        drop(observer);
    }

    #[test]
    fn backup_checkpoint_preserves_frozen_wal_failure_and_reopen_flag() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("frozen.lbug");
        let store = GraphStore::create(&path).unwrap();
        std::fs::write(directory.path().join("frozen.lbug.wal.checkpoint"), b"").unwrap();
        let error = store
            .checkpoint_waiting(std::time::Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(
            error.checkpoint_failure(),
            Some(crate::error::CheckpointFailure::FrozenWalPending)
        );
        assert!(store.reopen_required());
    }

    #[test]
    fn backup_checkpoint_timeout_releases_admission_for_live_connection() {
        let store = GraphStore::in_memory().unwrap();
        let conn = store.conn().unwrap();
        let started = std::time::Instant::now();
        let error = store
            .checkpoint_waiting(std::time::Duration::from_millis(20))
            .unwrap_err();
        assert!(
            error.to_string().contains("connections did not close"),
            "{error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        conn.query("RETURN 1").unwrap();
        drop(conn);
        store.checkpoint_waiting(std::time::Duration::ZERO).unwrap();
    }

    #[test]
    fn explicit_checkpoint_refuses_other_connections_without_blocking_commit() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            GraphStore::create(&directory.path().join("checkpoint-admission.lbug")).unwrap();
        let transaction = store.conn().unwrap();
        transaction.query("BEGIN TRANSACTION").unwrap();
        transaction
            .query("CREATE (:Meta {key: 'gate_transaction', value: 'pending'})")
            .unwrap();
        let refuse_native = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = std::sync::Arc::clone(&refuse_native);
        let observer =
            store
                .db
                .native_admission
                .set_observer(std::sync::Arc::new(move |_, operation| {
                    if operation == "checkpoint" && flag.load(std::sync::atomic::Ordering::Acquire)
                    {
                        panic!("busy checkpoint must be refused before native entry");
                    }
                }));
        let error = store.checkpoint().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("explicit CHECKPOINT is busy: 1 other store connection(s)")
        );
        for whitespace in [
            "\u{000B}", "\u{000C}", "\u{001C}", "\u{001D}", "\u{001E}", "\u{001F}", "\u{00A0}",
            "\u{1680}", "\u{180E}", "\u{2000}", "\u{2001}", "\u{2002}", "\u{2003}", "\u{2004}",
            "\u{2005}", "\u{2006}", "\u{2007}", "\u{2008}", "\u{2009}", "\u{200A}", "\u{2028}",
            "\u{2029}", "\u{202F}", "\u{205F}", "\u{3000}",
        ] {
            let checkpoint = format!("{whitespace}CHECKPOINT");
            assert!(statement_has_checkpoint(&checkpoint));
            let other = store.conn().unwrap();
            assert!(
                other
                    .query(&checkpoint)
                    .unwrap_err()
                    .to_string()
                    .contains("explicit CHECKPOINT is busy")
            );
        }
        transaction.query("COMMIT").unwrap();
        // Even an idle connection deliberately retains conservative refusal.
        assert!(store.checkpoint().is_err());
        drop(transaction);
        assert_eq!(store.db.native_admission.connection_count(), 0);
        refuse_native.store(false, std::sync::atomic::Ordering::Release);
        store.checkpoint().unwrap();
        for whitespace in ["\u{000B}", "\u{000C}", "\u{001C}", "\u{00A0}", "\u{180E}"] {
            let conn = store.conn().unwrap();
            conn.query(&format!("{whitespace}CHECKPOINT")).unwrap();
        }
        drop(observer);
        let dropped_transaction = store.conn().unwrap();
        dropped_transaction.query("BEGIN TRANSACTION").unwrap();
        dropped_transaction
            .query("CREATE (:Meta {key: 'rolled_back_gate', value: 'pending'})")
            .unwrap();
        drop(dropped_transaction); // Native rollback precedes RAII unregister.
        assert_eq!(store.db.native_admission.connection_count(), 0);
        store.checkpoint().unwrap();
        assert!(statement_has_checkpoint("/* prefix */ CHECKPOINT;"));
        assert!(statement_has_checkpoint(
            "RETURN 'safe'; // line\n CHECKPOINT"
        ));
        assert!(!statement_has_checkpoint("RETURN 'text; CHECKPOINT'"));
        assert!(!statement_has_checkpoint(
            "MATCH (m:Meta) RETURN m.checkpoint"
        ));
        assert!(!statement_has_checkpoint("/* CHECKPOINT */ RETURN 'value'"));
        assert!(statement_has_checkpoint("/* /* */ CHECKPOINT"));
        assert!(statement_has_checkpoint(r"RETURN `name\`; CHECKPOINT"));
        assert!(!statement_has_checkpoint("RETURN `text; CHECKPOINT`"));
        assert!(!statement_has_checkpoint("RETURN 'héllo; CHECKPOINT'"));
        assert!(!statement_has_checkpoint("MATCH (λ) RETURN λ"));
    }

    #[test]
    fn wrapper_verified_reads_overlap_and_commit_waits_for_native_entry() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let _admission_bound = store
            .db
            .native_admission
            .bound_test_admission(Instant::now() + Duration::from_secs(12));
        {
            let conn = store.conn().unwrap();
            conn.query("CREATE (:Meta {key: 'wrapper_witness', value: 'one'})")
                .unwrap();
        }
        // Begin before holding reader hooks so COMMIT itself attempts admission.
        let (begun, transaction_started) = mpsc::channel();
        let (commit, wait_for_commit) = mpsc::channel();
        let writer_store = Arc::clone(&store);
        let writer = std::thread::spawn(move || {
            let conn = writer_store.conn()?;
            conn.query("BEGIN TRANSACTION").map_err(StoreError::from)?;
            let _ = begun.send(());
            if wait_for_commit
                .recv_timeout(Duration::from_secs(8))
                .is_err()
            {
                return Err(StoreError::Query(
                    "fixture commit was never released".into(),
                ));
            }
            conn.query("COMMIT").map_err(StoreError::from)?;
            Ok::<_, StoreError>(())
        });
        let began = transaction_started
            .recv_timeout(Duration::from_secs(1))
            .is_ok();
        let (events, observed) = mpsc::channel();
        let mut release_senders = Vec::new();
        let mut release_receivers = Vec::new();
        for _ in 0..2 {
            let (send, receive) = mpsc::channel();
            release_senders.push(send);
            release_receivers.push(Mutex::new(receive));
        }
        let read_index = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let releases_ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let index = Arc::clone(&read_index);
        let success = Arc::clone(&releases_ok);
        let observer = store
            .db
            .native_admission
            .set_observer(Arc::new(move |mode, operation| {
                if mode == Mode::Read && operation == "execute" {
                    let reader = index.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    let _ = events.send("reader");
                    if reader >= 2
                        || release_receivers[reader]
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(3))
                            .is_err()
                    {
                        success.store(false, std::sync::atomic::Ordering::Release);
                    }
                } else if mode == Mode::Exclusive && operation == "query" {
                    let _ = events.send("commit");
                }
            }));
        let (prepared, prepared_reads) = mpsc::channel();
        let mut execution_senders = Vec::new();
        let mut readers = Vec::new();
        for _ in 0..2 {
            let store = Arc::clone(&store);
            let prepared = prepared.clone();
            let (execute, wait_to_execute) = mpsc::channel();
            execution_senders.push(execute);
            readers.push(std::thread::spawn(move || {
                store.with_read_deadline(Instant::now() + Duration::from_secs(8), || {
                    let conn = store.conn()?;
                    let mut statement = conn
                        .prepare("MATCH (m:Meta {key: 'wrapper_witness'}) RETURN m.value")
                        .map_err(StoreError::from)?;
                    let _ = prepared.send(());
                    if wait_to_execute
                        .recv_timeout(Duration::from_secs(3))
                        .is_err()
                    {
                        return Err(StoreError::Query("fixture read was never released".into()));
                    }
                    let mut rows = conn
                        .execute(&mut statement, vec![])
                        .map_err(StoreError::from)?;
                    Ok::<_, StoreError>(rows.next().is_some())
                })
            }));
        }
        // Finish both conservative preparations before holding shared executes.
        let both_prepared = prepared_reads.recv_timeout(Duration::from_secs(1)).is_ok()
            && prepared_reads.recv_timeout(Duration::from_secs(1)).is_ok();
        for execute in execution_senders {
            let _ = execute.send(());
        }
        let first = observed.recv_timeout(Duration::from_secs(1));
        let second = observed.recv_timeout(Duration::from_secs(1));
        let overlapping = first.as_ref().is_ok_and(|value| *value == "reader")
            && second.as_ref().is_ok_and(|value| *value == "reader");
        let _ = commit.send(());
        let attempt_deadline = Instant::now() + Duration::from_secs(1);
        while !store.db.native_admission.has_exclusive_waiter() && Instant::now() < attempt_deadline
        {
            std::thread::yield_now();
        }
        let commit_waiting = store.db.native_admission.has_exclusive_waiter();
        let entered_early = observed.try_recv().is_ok();
        for release in release_senders {
            let _ = release.send(());
        }
        let reader_results: Vec<_> = readers.into_iter().map(|worker| worker.join()).collect();
        let writer_result = writer.join();
        let commit_entered = observed.recv_timeout(Duration::from_secs(1));
        drop(observer);
        assert!(began && both_prepared);
        assert!(overlapping, "two actual read executes enter simultaneously");
        assert!(
            commit_waiting && !entered_early,
            "attempted COMMIT cannot enter while reader calls hold admission"
        );
        assert!(
            commit_entered
                .as_ref()
                .is_ok_and(|value| *value == "commit")
        );
        assert!(releases_ok.load(std::sync::atomic::Ordering::Acquire));
        for result in reader_results {
            assert!(result.unwrap().unwrap());
        }
        assert!(writer_result.unwrap().is_ok());
        assert_eq!(store.db.native_admission.connection_count(), 0);
    }

    #[test]
    fn dropping_manual_write_waits_for_held_native_read_before_rollback() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let _bound = store
            .db
            .native_admission
            .bound_test_admission(Instant::now() + Duration::from_secs(12));
        let (started, writer_started) = mpsc::channel();
        let (drop_writer, wait_to_drop) = mpsc::channel();
        let writer_store = Arc::clone(&store);
        let writer = std::thread::spawn(move || {
            let conn = writer_store.conn().unwrap();
            conn.query("BEGIN TRANSACTION").unwrap();
            conn.query("CREATE (:Meta {key: 'drop_rollback_witness', value: 'pending'})")
                .unwrap();
            let _ = started.send(std::thread::current().id());
            let _ = wait_to_drop.recv_timeout(Duration::from_secs(8));
            drop(conn);
        });
        let writer_id = writer_started.recv_timeout(Duration::from_secs(1));
        let (events, observed) = mpsc::channel();
        let (release_read, wait_for_release) = mpsc::channel();
        let wait_for_release = Mutex::new(wait_for_release);
        let release_ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let success = Arc::clone(&release_ok);
        let expected_writer = writer_id.as_ref().ok().copied();
        let observer = store
            .db
            .native_admission
            .set_observer(Arc::new(move |mode, operation| {
                if mode == Mode::Read && operation == "execute" {
                    let _ = events.send("reader");
                    if wait_for_release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .is_err()
                    {
                        success.store(false, std::sync::atomic::Ordering::Release);
                    }
                } else if operation == "drop"
                    && Some(std::thread::current().id()) == expected_writer
                {
                    let _ = events.send("rollback");
                }
            }));
        let reader_store = Arc::clone(&store);
        let reader = std::thread::spawn(move || {
            reader_store.with_read_deadline(Instant::now() + Duration::from_secs(8), || {
                let conn = reader_store.conn()?;
                let mut statement = conn
                    .prepare("MATCH (m:Meta) RETURN m.key")
                    .map_err(StoreError::from)?;
                let mut rows = conn
                    .execute(&mut statement, vec![])
                    .map_err(StoreError::from)?;
                let _ = rows.next();
                Ok::<_, StoreError>(())
            })
        });
        let read_held = observed.recv_timeout(Duration::from_secs(1));
        let _ = drop_writer.send(());
        let wait_until = Instant::now() + Duration::from_secs(1);
        while !store.db.native_admission.has_exclusive_waiter() && Instant::now() < wait_until {
            std::thread::yield_now();
        }
        let drop_waiting = store.db.native_admission.has_exclusive_waiter();
        let entered_early = observed.try_recv().is_ok();
        let _ = release_read.send(());
        let reader_result = reader.join();
        let writer_result = writer.join();
        let rollback_entered = observed.recv_timeout(Duration::from_secs(1));
        drop(observer);
        assert!(writer_id.is_ok());
        assert!(read_held.as_ref().is_ok_and(|event| *event == "reader"));
        assert!(drop_waiting && !entered_early);
        assert!(
            rollback_entered
                .as_ref()
                .is_ok_and(|event| *event == "rollback")
        );
        assert!(release_ok.load(std::sync::atomic::Ordering::Acquire));
        reader_result.unwrap().unwrap();
        writer_result.unwrap();
        assert_eq!(store.db.native_admission.connection_count(), 0);
        let conn = store.conn().unwrap();
        let mut rows = conn
            .query("MATCH (m:Meta {key: 'drop_rollback_witness'}) RETURN m.key")
            .unwrap();
        assert!(rows.next().is_none(), "implicit write rollback completed");
    }

    /// Exercise one native catalog while changed Symbol commits auto-checkpoint.
    #[test]
    fn concurrent_symbol_reads_and_checkpointed_commits_keep_catalog_valid() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::{Duration, Instant};

        struct CheckpointOverride(bool);
        impl Drop for CheckpointOverride {
            fn drop(&mut self) {
                CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(self.0));
            }
        }
        let previous = CHECKPOINT_EVERY_COMMIT.with(|flag| flag.replace(true));
        let override_guard = CheckpointOverride(previous);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("concurrent.lbug");
        let store = Arc::new(GraphStore::create(&path).unwrap());
        drop(override_guard); // Configuration belongs to this opened handle.
        let symbol = nestweaver_schema::Symbol {
            uid: "sym:concurrency:witness".into(),
            name: "witness".into(),
            kind: nestweaver_schema::SymbolKind::Function,
            repo_uid: "repo:concurrency".into(),
            file_path: "witness.rs".into(),
            start_line: 1,
            end_line: 1,
            signature: "fn witness()".into(),
            summary: None,
            content_hash: "initial".into(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: nestweaver_schema::Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        store.insert_symbol(&symbol).unwrap();
        assert_eq!(
            store
                .lookup_symbols_by_repo("repo:concurrency")
                .unwrap()
                .len(),
            1
        );

        let start = Arc::new(Barrier::new(3));
        let reads = Arc::new(AtomicUsize::new(0));
        let commits = Arc::new(AtomicUsize::new(0));
        // This is an integrity stress test, not a throughput assertion. Retain
        // all reads/commits but allow contended CI hosts to finish the workload
        // (about 61 s in CI, about 120 s on a dev box; the deadline is a hang guard).
        let deadline = Instant::now() + Duration::from_secs(600);
        let reader = {
            let store = Arc::clone(&store);
            let start = Arc::clone(&start);
            let reads = Arc::clone(&reads);
            let commits = Arc::clone(&commits);
            std::thread::spawn(move || -> Result<(), String> {
                start.wait();
                for _ in 0..4096 {
                    if Instant::now() >= deadline {
                        return Err("reader deadline exceeded".into());
                    }
                    let rows = store
                        .with_read_deadline(
                            deadline.min(Instant::now() + Duration::from_secs(30)),
                            || store.lookup_symbols_by_repo("repo:concurrency"),
                        )
                        .map_err(|error| error.to_string())?;
                    if rows.len() != 1 || rows[0].name != "witness" {
                        return Err(format!("invalid concurrent Symbol result: {rows:?}"));
                    }
                    let count = reads.fetch_add(1, Ordering::SeqCst) + 1;
                    if count.is_multiple_of(256) {
                        eprintln!(
                            "catalog fixture reads={count} commits={} generation={}",
                            commits.load(Ordering::SeqCst),
                            store.graph_generation()
                        );
                    }
                    std::thread::yield_now();
                }
                Ok(())
            })
        };
        let writer = {
            let store = Arc::clone(&store);
            let start = Arc::clone(&start);
            let reads = Arc::clone(&reads);
            let commits = Arc::clone(&commits);
            std::thread::spawn(move || -> Result<(), String> {
                start.wait();
                for iteration in 0..128 {
                    if Instant::now() >= deadline {
                        return Err("writer deadline exceeded".into());
                    }
                    let connection = store
                        .begin_transaction()
                        .map_err(|error| error.to_string())?;
                    connection.set_query_timeout(30_000);
                    let mut statement = connection
                        .prepare("MATCH (s:Symbol {uid: $uid}) SET s.content_hash = $hash")
                        .map_err(|error| error.to_string())?;
                    connection
                        .execute(
                            &mut statement,
                            vec![
                                ("uid", lbug::Value::String("sym:concurrency:witness".into())),
                                ("hash", lbug::Value::String(format!("commit-{iteration}"))),
                            ],
                        )
                        .map_err(|error| error.to_string())?;
                    drop(statement);
                    store
                        .commit_transaction(&connection)
                        .map_err(|error| error.to_string())?;
                    // Each changed commit uses the per-handle forced checkpoint setting.
                    if store.reopen_required() {
                        return Err("commit deferred its forced checkpoint".into());
                    }
                    store.bump_graph_generation();
                    let count = commits.fetch_add(1, Ordering::SeqCst) + 1;
                    if count.is_multiple_of(16) {
                        eprintln!(
                            "catalog fixture commits={count} reads={} generation={}",
                            reads.load(Ordering::SeqCst),
                            store.graph_generation()
                        );
                    }
                    std::thread::yield_now();
                }
                Ok(())
            })
        };
        eprintln!(
            "catalog fixture private_db={} auto_checkpoint_every_commit=true",
            path.display()
        );
        start.wait();
        // Join both children before asserting, so a recoverable failure never detaches one.
        let reader_result = reader.join();
        let writer_result = writer.join();
        eprintln!(
            "catalog fixture final reads={} commits={}",
            reads.load(Ordering::SeqCst),
            commits.load(Ordering::SeqCst)
        );
        reader_result
            .expect("reader thread panicked")
            .expect("reader failed");
        writer_result
            .expect("writer thread panicked")
            .expect("writer failed");
        assert_eq!(reads.load(Ordering::SeqCst), 4096);
        assert_eq!(commits.load(Ordering::SeqCst), 128);
        assert_eq!(
            store.lookup_symbols_by_repo("repo:concurrency").unwrap()[0].content_hash,
            "commit-127"
        );
    }

    /// nw-670 re-review N3: a database a newer binary never opened writable
    /// lacks PROJECT_INCLUDES_REPO (read-only opens run no schema init).
    /// Membership reads treat that as "no durable membership", not an error.
    #[test]
    fn project_membership_reads_tolerate_a_missing_repo_table() {
        let store = GraphStore::in_memory().unwrap();
        store
            .conn()
            .unwrap()
            .query("DROP TABLE PROJECT_INCLUDES_REPO")
            .unwrap();
        assert!(store.project_member_repo_uids("proj:x").unwrap().is_empty());
        assert!(store.list_project_symbol_uids("proj:x").unwrap().is_empty());
        store.project_link_scopes().unwrap();
    }

    /// nw-670 re-review (optional): the REFERENCES_CODE tables recreated by
    /// `truncate_references_code_edges` are durable — they survive a
    /// checkpoint, close and reopen, empty and writable.
    #[test]
    fn truncated_references_code_tables_survive_checkpoint_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let store = GraphStore::create(&db).unwrap();
        store.truncate_references_code_edges().unwrap();
        store.checkpoint().unwrap();
        drop(store);

        let reopened = GraphStore::open(&db).unwrap();
        assert_eq!(reopened.count_references_code_edges().unwrap(), 0);
        assert!(
            reopened
                .references_code_edges_for_notes(&["note:none".to_string()])
                .unwrap()
                .is_empty(),
            "both tables are queryable after reopen"
        );
        reopened.truncate_references_code_edges().unwrap();
        assert!(reopened.list_references_code_edges().unwrap().is_empty());
    }

    #[test]
    fn scoped_read_deadline_bounds_rust_row_collection_and_restores() {
        let store = GraphStore::in_memory().unwrap();
        let collect = || {
            crate::read::collect_tolerating_corrupt(
                [Ok(1), Ok(2), Ok(3)].into_iter(),
                "deadline-fixture",
            )
        };
        let normal = collect().unwrap().0;
        let enough = store.with_read_deadline(
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            collect,
        );
        assert_eq!(enough.unwrap().0, normal);
        let expired = store.with_read_deadline(std::time::Instant::now(), collect);
        assert!(matches!(
            expired,
            Err(StoreError::Cancelled(crate::CancelReason::Timeout))
        ));
        assert_eq!(collect().unwrap().0, normal);
    }

    #[test]
    fn native_read_timeout_interrupts_work_and_releases_its_connection() {
        let store = GraphStore::in_memory().unwrap();
        {
            let conn = store.conn().unwrap();
            conn.query("CREATE NODE TABLE DeadlineProbe(id INT64, PRIMARY KEY(id))")
                .unwrap();
            conn.query("UNWIND range(1, 500) AS n CREATE (:DeadlineProbe {id: n})")
                .unwrap();
        }
        let started = std::time::Instant::now();
        let outcome = store.with_read_deadline(started + std::time::Duration::from_millis(250), || {
            // A positive timeout must reach the native connection. An already
            // expired scope is tested separately and cannot satisfy this test.
            let conn = store.conn().unwrap();
            conn.query("MATCH (a:DeadlineProbe), (b:DeadlineProbe), (c:DeadlineProbe), (d:DeadlineProbe) RETURN sum((a.id * b.id + c.id * d.id) % 7)")
                .map(|_| ()).map_err(|error| error.to_string())
        });
        let error = outcome.expect_err("cross-product read must exhaust the native query timer");
        assert!(
            error.to_lowercase().contains("interrupt") || error.to_lowercase().contains("timeout"),
            "wrong failure: {error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(store.count_symbols().unwrap(), 0);
        assert!(
            store
                .conn()
                .unwrap()
                .query("MATCH (n:DeadlineProbe) RETURN count(n)")
                .is_ok()
        );
    }

    #[test]
    fn scoped_read_deadlines_refuse_expired_restore_and_cannot_be_extended() {
        let store = GraphStore::in_memory().unwrap();
        let expired = std::time::Instant::now();
        store.with_read_deadline(expired, || {
            std::thread::scope(|scope| {
                assert_eq!(
                    scope
                        .spawn(|| store.count_symbols().unwrap())
                        .join()
                        .unwrap(),
                    0
                );
            });
            assert!(matches!(
                store.count_symbols(),
                Err(StoreError::Cancelled(_))
            ));
            store.with_read_deadline(expired + std::time::Duration::from_secs(30), || {
                assert!(matches!(
                    store.count_symbols(),
                    Err(StoreError::Cancelled(_))
                ));
            });
            assert!(matches!(
                store.count_symbols(),
                Err(StoreError::Cancelled(_))
            ));
        });
        assert_eq!(store.count_symbols().unwrap(), 0);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.with_read_deadline(expired, || panic!("test unwind"));
        }));
        assert_eq!(store.count_symbols().unwrap(), 0);
        store.with_read_deadline(
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            || {
                store.with_read_deadline(std::time::Instant::now(), || {
                    assert!(matches!(
                        store.count_symbols(),
                        Err(StoreError::Cancelled(_))
                    ));
                });
                assert_eq!(store.count_symbols().unwrap(), 0);
            },
        );
    }

    #[test]
    fn constructors_fix_the_store_access_capability() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mode.lbug");
        let created = GraphStore::create(&path).unwrap();
        assert_eq!(created.access_mode(), GraphStoreAccessMode::ReadWrite);
        drop(created);
        let read_only = GraphStore::open_read_only(&path).unwrap();
        assert_eq!(read_only.access_mode(), GraphStoreAccessMode::ReadOnly);
        drop(read_only);
        assert_eq!(
            GraphStore::open(&path).unwrap().access_mode(),
            GraphStoreAccessMode::ReadWrite
        );
        assert_eq!(
            GraphStore::in_memory().unwrap().access_mode(),
            GraphStoreAccessMode::ReadWrite
        );
    }

    #[test]
    fn publication_identity_is_created_once_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.lbug");
        let created = GraphStore::create(&path).unwrap();
        let first = created.publication_identity().unwrap().unwrap();
        assert!(uuid::Uuid::parse_str(&first.brain_uuid).is_ok());
        assert!(uuid::Uuid::parse_str(&first.publication_uuid).is_ok());
        assert_ne!(first.brain_uuid, first.publication_uuid);
        drop(created);

        let reopened = GraphStore::open(&path).unwrap();
        assert_eq!(
            reopened.publication_identity().unwrap(),
            Some(first.clone())
        );
        drop(reopened);

        let read_only = GraphStore::open_read_only(&path).unwrap();
        assert_eq!(read_only.publication_identity().unwrap(), Some(first));
    }

    #[test]
    fn staged_publication_inherits_brain_and_gets_fresh_publication() {
        let dir = tempfile::tempdir().unwrap();
        let incumbent_path = dir.path().join("incumbent.lbug");
        let incumbent = GraphStore::create(&incumbent_path).unwrap();
        let incumbent_identity = incumbent.publication_identity().unwrap().unwrap();
        let staged_identity = incumbent_identity.next_publication().unwrap();
        assert_eq!(staged_identity.brain_uuid, incumbent_identity.brain_uuid);
        assert_ne!(
            staged_identity.publication_uuid,
            incumbent_identity.publication_uuid
        );

        let staged_path = dir.path().join("staged.lbug");
        let staged =
            GraphStore::create_with_publication_identity(&staged_path, &staged_identity).unwrap();
        assert_eq!(
            staged.publication_identity().unwrap(),
            Some(staged_identity.clone())
        );
        drop(staged);

        let reopened = GraphStore::open_read_only(&staged_path).unwrap();
        assert_eq!(
            reopened.publication_identity().unwrap(),
            Some(staged_identity)
        );
    }

    #[test]
    fn staged_publication_creation_never_overwrites_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.lbug");
        let incumbent = GraphStore::create(&path).unwrap();
        let incumbent_identity = incumbent.publication_identity().unwrap().unwrap();
        let staged_identity = incumbent_identity.next_publication().unwrap();
        drop(incumbent);

        let error = GraphStore::create_with_publication_identity(&path, &staged_identity)
            .err()
            .expect("existing database must be refused")
            .to_string();
        assert!(
            error.contains("refusing to create staged publication"),
            "{error}"
        );

        let reopened = GraphStore::open_read_only(&path).unwrap();
        assert_eq!(
            reopened.publication_identity().unwrap(),
            Some(incumbent_identity)
        );
    }

    #[test]
    fn staged_publication_authority_distinguishes_fresh_creation_from_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let identity = PublicationIdentity {
            brain_uuid: uuid::Uuid::new_v4().to_string(),
            publication_uuid: uuid::Uuid::new_v4().to_string(),
        };

        let fresh_path = dir.path().join("fresh.lbug");
        let fresh = acquire_db_write_lease(&fresh_path).unwrap();
        assert!(fresh.authorizes_fresh_creation(&fresh_path));
        let store = GraphStore::create_with_publication_identity_and_authority(
            &fresh_path,
            &identity,
            &fresh,
        )
        .unwrap();
        assert_eq!(
            store.publication_identity().unwrap(),
            Some(identity.clone())
        );
        drop(store);
        drop(fresh);

        let replaced_path = dir.path().join("replaced-empty.lbug");
        let replaced = acquire_db_write_lease(&replaced_path).unwrap();
        std::fs::rename(&replaced_path, dir.path().join("original-empty.lbug")).unwrap();
        std::fs::write(&replaced_path, b"").unwrap();
        let error = GraphStore::create_with_publication_identity_and_authority(
            &replaced_path,
            &identity,
            &replaced,
        )
        .err()
        .expect("a replacement zero-byte inode must not inherit freshness");
        assert!(error.to_string().contains("pre-existing database"));
        assert_eq!(std::fs::metadata(&replaced_path).unwrap().len(), 0);
        drop(replaced);

        let existing_path = dir.path().join("existing-empty.lbug");
        std::fs::write(&existing_path, b"").unwrap();
        let existing = acquire_db_write_lease(&existing_path).unwrap();
        assert!(!existing.authorizes_fresh_creation(&existing_path));
        let error = GraphStore::create_with_publication_identity_and_authority(
            &existing_path,
            &identity,
            &existing,
        )
        .err()
        .expect("pre-existing empty file must not acquire creation provenance");
        assert!(error.to_string().contains("pre-existing database"));
        assert_eq!(std::fs::metadata(&existing_path).unwrap().len(), 0);

        let wrong_path = dir.path().join("wrong.lbug");
        let error = GraphStore::create_with_publication_identity_and_authority(
            &wrong_path,
            &identity,
            &existing,
        )
        .err()
        .expect("a sibling authority must be rejected");
        assert!(error.to_string().contains("does not cover database"));
        assert!(!wrong_path.exists());
    }

    #[test]
    fn expected_brain_uuid_is_value_checked_and_mismatch_fails_closed() {
        let store = GraphStore::in_memory().unwrap();
        let identity = store.publication_identity().unwrap().unwrap();
        let expected = uuid::Uuid::parse_str(&identity.brain_uuid).unwrap();
        let alternate_spelling = expected.as_braced().to_string().to_uppercase();
        assert_eq!(
            store.assert_brain_uuid(&alternate_spelling).unwrap(),
            identity
        );

        let foreign = uuid::Uuid::new_v4().to_string();
        let error = store.assert_brain_uuid(&foreign).unwrap_err().to_string();
        assert!(error.contains("brain identity mismatch"), "{error}");
        assert!(error.contains(&foreign), "{error}");
        assert!(error.contains(&identity.brain_uuid), "{error}");
    }

    #[test]
    fn partial_publication_identity_fails_closed() {
        let store = GraphStore::in_memory().unwrap();
        let conn = store.conn().unwrap();
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $key}) DETACH DELETE m")
            .unwrap();
        conn.execute(
            &mut statement,
            vec![(
                "key",
                lbug::Value::String(PUBLICATION_UUID_META_KEY.to_string()),
            )],
        )
        .unwrap();

        let error = store.publication_identity().unwrap_err().to_string();
        assert!(error.contains("incomplete publication identity"), "{error}");
        let error = store.ensure_publication_identity().unwrap_err().to_string();
        assert!(error.contains("incomplete publication identity"), "{error}");
    }

    #[test]
    fn malformed_publication_identity_fails_closed() {
        let store = GraphStore::in_memory().unwrap();
        let conn = store.conn().unwrap();
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $key}) SET m.value = $value")
            .unwrap();
        conn.execute(
            &mut statement,
            vec![
                ("key", lbug::Value::String(BRAIN_UUID_META_KEY.to_string())),
                ("value", lbug::Value::String("not-a-uuid".to_string())),
            ],
        )
        .unwrap();

        let error = store.publication_identity().unwrap_err().to_string();
        assert!(error.contains("invalid brain_uuid metadata"), "{error}");
        let error = store.ensure_publication_identity().unwrap_err().to_string();
        assert!(error.contains("invalid brain_uuid metadata"), "{error}");
    }

    #[test]
    fn equivalent_publication_identity_uuid_encodings_cannot_bypass_distinctness() {
        let store = GraphStore::in_memory().unwrap();
        let identity = store.publication_identity().unwrap().unwrap();
        let publication_uuid = uuid::Uuid::parse_str(&identity.publication_uuid).unwrap();
        let conn = store.conn().unwrap();
        for (key, value) in [
            (
                BRAIN_UUID_META_KEY,
                publication_uuid.simple().to_string().to_uppercase(),
            ),
            (
                PUBLICATION_UUID_META_KEY,
                publication_uuid.hyphenated().to_string(),
            ),
        ] {
            let mut statement = conn
                .prepare("MATCH (m:Meta {key: $key}) SET m.value = $value")
                .unwrap();
            conn.execute(
                &mut statement,
                vec![
                    ("key", lbug::Value::String(key.to_string())),
                    ("value", lbug::Value::String(value)),
                ],
            )
            .unwrap();
        }

        let error = store.publication_identity().unwrap_err().to_string();
        assert!(error.contains("must be distinct"), "{error}");
    }

    #[test]
    fn index_publication_lease_is_send_without_a_held_mutex_guard() {
        fn assert_send<T: Send>() {}
        assert_send::<IndexPublicationLease<'static>>();
    }

    /// nw-126: the signature observed on the production database after a
    /// SIGKILLed daemon — `.wal` present, `.shadow` absent. lbug reports
    /// "IO exception: Cannot open file <db>.shadow: No such file or directory",
    /// which the stale-CHECKPOINT matcher cannot recognise, so nothing
    /// recovered and every open failed.
    #[test]
    fn orphaned_wal_error_is_distinguished_from_a_stale_checkpoint() {
        let orphan = "database error: IO exception: Cannot open file \
                      /x/brain.lbug.shadow: No such file or directory";
        assert!(is_orphaned_wal_error(orphan));
        assert!(
            !is_stale_checkpoint_error(orphan),
            "the existing checkpoint matcher must NOT claim this case — that it \
             does not is exactly why the database stayed unopenable"
        );

        let checkpoint = "wal.checkpoint header does not match";
        assert!(is_stale_checkpoint_error(checkpoint));
        assert!(!is_orphaned_wal_error(checkpoint));
    }

    #[test]
    fn orphaned_wal_quarantine_preserves_both_logs_on_collision() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let source = dir.path().join("brain.lbug.wal");
        let destination = dir.path().join("brain.lbug.wal.orphaned-42");
        std::fs::write(&source, b"new evidence").unwrap();
        std::fs::write(&destination, b"previous evidence").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();

        assert!(quarantine_orphaned_wal_at(&db, Some(&authority), 42).is_none());
        assert_eq!(std::fs::read(&source).unwrap(), b"new evidence");
        assert_eq!(std::fs::read(&destination).unwrap(), b"previous evidence");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn checkpoint_quarantine_preserves_both_artifacts_on_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let checkpoint = dir.path().join("brain.lbug.wal.checkpoint");
        let shadow = dir.path().join("brain.lbug.shadow");
        let prior_checkpoint = dir.path().join("brain.lbug.wal.checkpoint.stale-42");
        let prior_shadow = dir.path().join("brain.lbug.shadow.stale-42");
        std::fs::write(&checkpoint, b"new checkpoint").unwrap();
        std::fs::write(&shadow, b"").unwrap();
        std::fs::write(&prior_checkpoint, b"old checkpoint").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();

        assert!(quarantine_stale_checkpoint_at(&db, Some(&authority), 42).is_none());
        assert_eq!(std::fs::read(&checkpoint).unwrap(), b"new checkpoint");
        assert_eq!(std::fs::read(&prior_checkpoint).unwrap(), b"old checkpoint");
        assert!(shadow.exists());

        std::fs::remove_file(&prior_checkpoint).unwrap();
        std::fs::write(&prior_shadow, b"old shadow").unwrap();
        assert_eq!(
            quarantine_stale_checkpoint_at(&db, Some(&authority), 42),
            Some(prior_checkpoint.clone())
        );
        assert_eq!(std::fs::read(&prior_checkpoint).unwrap(), b"new checkpoint");
        assert_eq!(std::fs::read(&prior_shadow).unwrap(), b"old shadow");
        assert_eq!(std::fs::read(&shadow).unwrap(), b"");
    }

    /// The orphan is moved aside, never discarded: a WAL can hold
    /// committed work, and destroying it to clear an outage would swap one
    /// data-loss story for another.
    #[test]
    fn orphaned_wal_is_quarantined_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"db").unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal"), b"orphan-contents").unwrap();
        assert!(quarantine_orphaned_wal(&db, None).is_none());
        assert!(dir.path().join("brain.lbug.wal").exists());

        let sibling = dir.path().join("sibling.lbug");
        let wrong = acquire_db_write_lease(&sibling).unwrap();
        assert!(quarantine_orphaned_wal(&db, Some(&wrong)).is_none());
        assert!(dir.path().join("brain.lbug.wal").exists());
        drop(wrong);

        let authority = acquire_db_write_lease(&db).unwrap();

        let moved = quarantine_orphaned_wal(&db, Some(&authority))
            .expect("orphaned wal must be quarantined");

        assert!(
            !dir.path().join("brain.lbug.wal").exists(),
            "wal moved aside"
        );
        assert!(moved.exists(), "quarantined copy must still exist");
        assert_eq!(
            std::fs::read(&moved).unwrap(),
            b"orphan-contents",
            "contents must be preserved verbatim — quarantine, not deletion"
        );
        assert!(db.exists(), "the database itself is untouched");
    }

    /// A `.wal` WITH its `.shadow` is a normal replayable log. Quarantining it
    /// would discard recoverable committed work, so the guard must decline.
    #[test]
    fn wal_with_its_shadow_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"db").unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal"), b"live").unwrap();
        std::fs::write(dir.path().join("brain.lbug.shadow"), b"shadow").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();

        assert!(
            quarantine_orphaned_wal(&db, Some(&authority)).is_none(),
            "a wal accompanied by its shadow must never be moved"
        );
        assert!(dir.path().join("brain.lbug.wal").exists());
    }

    /// A frozen `.wal.checkpoint` beside the `.wal` means a checkpoint was
    /// interrupted. lbug unlinks `.shadow` BEFORE it clears the frozen log, so
    /// this state has no `.shadow` either. The active `.wal` then holds writes
    /// committed after the checkpoint began: it is not an orphan, and moving it
    /// aside would open the database without them.
    #[test]
    fn wal_beside_a_frozen_checkpoint_wal_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"db").unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal"), b"live-after-checkpoint").unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"frozen").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();

        assert!(
            quarantine_orphaned_wal(&db, Some(&authority)).is_none(),
            "a wal beside a frozen checkpoint wal must never be moved"
        );
        assert_eq!(
            std::fs::read(dir.path().join("brain.lbug.wal")).unwrap(),
            b"live-after-checkpoint"
        );
        assert!(dir.path().join("brain.lbug.wal.checkpoint").exists());
    }

    /// No `.wal` at all is not an orphan case.
    #[test]
    fn absent_wal_is_not_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"db").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(quarantine_orphaned_wal(&db, Some(&authority)).is_none());
    }

    #[test]
    fn non_owner_token_cannot_change_publication_generation_state() {
        let store = GraphStore::in_memory().unwrap();
        let owner = store.acquire_index_publication_lease().unwrap();
        let impostor = owner.token.wrapping_add(1);

        assert!(
            store
                .reserve_index_publication_generation(impostor)
                .unwrap_err()
                .to_string()
                .contains("not owned")
        );
        assert_eq!(owner.reserve_generation().unwrap(), 1);
        assert!(
            store
                .complete_index_publication_generation(impostor)
                .unwrap_err()
                .to_string()
                .contains("not owned")
        );
        assert_eq!(store.graph_generation(), 1);
    }

    #[test]
    fn in_memory_publication_preflight_rejects_exhaustion_before_graph_mutation() {
        let store = GraphStore::in_memory().unwrap();
        store.graph_generation.store(u64::MAX, Ordering::Release);
        let publication = store.acquire_index_publication_lease().unwrap();

        let result = (|| -> Result<(), StoreError> {
            publication.preflight_transient_generation()?;
            store.insert_repo(&nestweaver_schema::Repo {
                uid: "repo:must-not-exist".into(),
                url: "https://example.test/must-not-exist".into(),
                indexed_sha: "never".into(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: None,
            })
        })();

        assert!(result.unwrap_err().to_string().contains("exhausted"));
        assert!(store.lookup_repo("repo:must-not-exist").unwrap().is_none());
        assert_eq!(store.graph_generation(), u64::MAX);
    }

    #[test]
    fn in_memory_publication_preflight_allows_exactly_one_remaining_successor() {
        let store = GraphStore::in_memory().unwrap();
        store
            .graph_generation
            .store(u64::MAX - 1, Ordering::Release);
        let publication = store.acquire_index_publication_lease().unwrap();

        publication.preflight_transient_generation().unwrap();
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:last-generation".into(),
                url: "https://example.test/last-generation".into(),
                indexed_sha: "last".into(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: None,
            })
            .unwrap();

        assert_eq!(store.try_bump_graph_generation().unwrap(), u64::MAX);
        assert!(store.lookup_repo("repo:last-generation").unwrap().is_some());
    }

    #[test]
    fn try_bump_recovers_an_abandoned_reservation_when_lease_is_unowned() {
        // nw-091 / Bug 3A: a publisher that reserved the dirty generation then
        // dropped its lease without completing (a crash) leaves `base = Some`. The
        // old ungated admin bump failed closed on that forever ("already
        // reserved"), wedging every remove_vault/merge_instance/prune_stale. Now
        // an UNOWNED leftover reservation is recovered.
        let store = GraphStore::in_memory().unwrap();
        let g0 = store.graph_generation();
        {
            let lease = store.acquire_index_publication_lease().unwrap();
            lease.reserve_generation().unwrap(); // base = Some(g0), generation = dirty g0+1
            // Drop WITHOUT complete/cancel → abandoned: base stays Some, owner → None.
        }
        let bumped = store
            .try_bump_graph_generation()
            .expect("an abandoned reservation must be recovered, not wedge the admin bump");
        assert!(bumped > g0, "generation advanced after recovery");
        // A second bump also works — the abandoned base was cleared.
        assert!(store.try_bump_graph_generation().unwrap() > bumped);
    }

    #[test]
    fn try_bump_still_fails_closed_while_a_live_lease_holds_a_reservation() {
        // The recovery must NOT clobber a genuinely in-flight publication: while a
        // lease is HELD, the admin bump must still fail closed.
        let store = GraphStore::in_memory().unwrap();
        let lease = store.acquire_index_publication_lease().unwrap();
        lease.reserve_generation().unwrap(); // base = Some, owner = Some (held)
        let err = store.try_bump_graph_generation().unwrap_err();
        assert!(
            err.to_string().contains("already reserved"),
            "a live publication must not be clobbered, got: {err}"
        );
        drop(lease); // release the lease → the reservation becomes abandoned
        assert!(
            store.try_bump_graph_generation().is_ok(),
            "after the lease is dropped, the abandoned reservation is recovered"
        );
    }

    #[test]
    fn transient_preflight_recovers_an_abandoned_reservation() {
        // The lease-guarded transient/admin preflight must also recover (it holds
        // the exclusive lease, so a leftover base is provably abandoned).
        let store = GraphStore::in_memory().unwrap();
        {
            let lease = store.acquire_index_publication_lease().unwrap();
            lease.reserve_generation().unwrap();
            // abandon
        }
        let lease2 = store.acquire_index_publication_lease().unwrap();
        lease2
            .preflight_transient_generation()
            .expect("transient preflight must recover an abandoned reservation, not fail closed");
    }

    #[test]
    fn stale_checkpoint_error_recognized() {
        let real = "Runtime exception: Database ID for temporary file \
                    '/x/db.lbug.wal.checkpoint' does not match the current database. \
                    Please delete this file and restart.";
        assert!(is_stale_checkpoint_error(real));
        assert!(!is_stale_checkpoint_error("database is locked"));
        assert!(!is_stale_checkpoint_error(
            "some other wal.checkpoint issue"
        ));
    }

    /// nw-373. The deleted doc sentence claimed that reaching this error already
    /// implied nobody else held the write lock. A READ-ONLY open never asks for
    /// that lock, so it could never have observed the lock error the inference
    /// relied on — and it was deleting `.wal.checkpoint` and `.shadow` of a
    /// database the daemon was writing.
    ///
    /// The counterweight is the second half: the read-WRITE self-heal that this
    /// recovery exists for must still fire, or the fix trades a data hazard for
    /// the crash-loop outage it was written to end.
    #[test]
    fn a_read_only_open_cannot_delete_checkpoint_sidecars_it_never_locked() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.lbug");
        let cp = dir.path().join("db.lbug.wal.checkpoint");
        let shadow = dir.path().join("db.lbug.shadow");
        std::fs::write(&cp, b"stale-checkpoint-bytes").unwrap();
        std::fs::write(&shadow, b"").unwrap();

        assert!(quarantine_stale_checkpoint(&db, None).is_none());
        assert!(cp.exists(), "the checkpoint must survive a read-only open");
        assert!(shadow.exists(), "and so must the shadow");

        let sibling = dir.path().join("sibling.lbug");
        let wrong = acquire_db_write_lease(&sibling).unwrap();
        assert!(
            quarantine_stale_checkpoint(&db, Some(&wrong)).is_none(),
            "a sibling authority must preserve every artifact"
        );
        assert!(cp.exists());
        assert!(shadow.exists());
        drop(wrong);

        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(
            quarantine_stale_checkpoint(&db, Some(&authority)).is_some(),
            "the read-write self-heal is the reason this recovery exists and must \
             still fire — gating it into uselessness would restore the crash loop"
        );
        assert!(!cp.exists());
        assert!(!shadow.exists());
    }

    #[test]
    fn removes_stale_checkpoint_only_when_shadow_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.lbug");
        let cp = dir.path().join("db.lbug.wal.checkpoint");
        let shadow = dir.path().join("db.lbug.shadow");

        // Empty shadow + checkpoint present → recover (move both aside).
        std::fs::write(&cp, b"stale-checkpoint-bytes").unwrap();
        std::fs::write(&shadow, b"").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(quarantine_stale_checkpoint(&db, Some(&authority)).is_some());
        assert!(!cp.exists(), "stale checkpoint should be moved aside");
        assert!(!shadow.exists(), "empty shadow should be moved aside");

        // Non-empty shadow (possible live writer) → do NOT touch the checkpoint.
        std::fs::write(&cp, b"stale").unwrap();
        std::fs::write(&shadow, b"live-writer-state").unwrap();
        assert!(quarantine_stale_checkpoint(&db, Some(&authority)).is_none());
        assert!(
            cp.exists(),
            "must not remove checkpoint when shadow is non-empty"
        );
    }

    #[test]
    fn graph_generation_increments() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        assert_eq!(store.graph_generation(), 0);
        store.bump_graph_generation();
        assert_eq!(store.graph_generation(), 1);
        store.bump_graph_generation();
        assert_eq!(store.graph_generation(), 2);
    }

    /// P0.2: the persisted generation survives a reopen. Open → bump+persist
    /// (simulating the `index` path) → drop → reopen → the counter reflects the
    /// incremented value, NOT 0.
    #[test]
    fn graph_generation_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");

        {
            let store = GraphStore::open_or_create(&db_path).unwrap();
            assert_eq!(store.graph_generation(), 0, "fresh store starts at 0");
            // Simulate the end of a graph-mutating operation.
            store.bump_and_persist_generation();
            store.bump_and_persist_generation();
            assert_eq!(store.graph_generation(), 2);
        }

        // Reopen: the in-memory counter is restored from the sidecar.
        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        assert_eq!(
            reopened.graph_generation(),
            2,
            "generation must survive reopen and NOT reset to 0"
        );
    }

    #[test]
    fn dirty_index_publication_ignores_stale_generation_and_pagerank_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let generation_path = PathBuf::from(format!("{}.generation", db_path.display()));
        let pagerank_path = PathBuf::from(format!("{}.pagerank.json", db_path.display()));
        let dirty_path = PathBuf::from(format!("{}.index-dirty", db_path.display()));

        {
            let store = GraphStore::open_or_create(&db_path).unwrap();
            for _ in 0..7 {
                store.bump_graph_generation();
            }
            store.save_graph_generation(&generation_path).unwrap();
        }
        std::fs::write(&pagerank_path, r#"{"stale":1.0}"#).unwrap();
        std::fs::write(&dirty_path, b"dirty").unwrap();

        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        assert_ne!(
            reopened.graph_generation(),
            7,
            "a dirty publication must not restore the stale canonical generation"
        );
        reopened.load_pagerank_cache(&pagerank_path).unwrap();
        assert!(
            reopened.pagerank_scores().is_err(),
            "a dirty publication must not load canonical PageRank from before the graph commit"
        );
        // nw-C1: the same marker is now READ BACK, not merely tested for
        // existence. An unparseable payload is still `Present` — dirty, but
        // carrying no writer to attribute the publication to.
        let state = reopened.index_publication_marker_state();
        assert!(state.is_dirty());
        assert_eq!(state.record().unwrap().writer_pid, None);
        assert!(!reopened.wait_until_index_publication_clean(std::time::Duration::from_millis(30)));
    }

    #[test]
    fn unreadable_index_publication_marker_fails_closed_for_generation_and_pagerank() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let generation_path = PathBuf::from(format!("{}.generation", db_path.display()));
        let pagerank_path = PathBuf::from(format!("{}.pagerank.json", db_path.display()));
        let dirty_path = PathBuf::from(format!("{}.index-dirty", db_path.display()));

        {
            let store = GraphStore::open_or_create(&db_path).unwrap();
            for _ in 0..7 {
                store.bump_graph_generation();
            }
            store.save_graph_generation(&generation_path).unwrap();
        }
        std::fs::write(&pagerank_path, r#"{"stale":1.0}"#).unwrap();
        std::fs::create_dir(&dirty_path).unwrap();

        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        assert_eq!(
            reopened.graph_generation(),
            8,
            "an unreadable marker must reserve the monotonic canonical successor"
        );
        reopened.load_pagerank_cache(&pagerank_path).unwrap();
        assert!(
            reopened.pagerank_scores().is_err(),
            "an unreadable marker must make canonical PageRank non-authoritative"
        );
        // nw-C1: "cannot tell" must stay distinguishable from "present".
        // Recovery keys on this: an unreadable marker is never abandoned.
        let state = reopened.index_publication_marker_state();
        assert!(
            matches!(
                state,
                crate::index_publication::MarkerState::Undeterminable(_)
            ),
            "an unreadable marker must not read as a present, attributable one: {state:?}"
        );
        assert!(state.is_dirty());
        assert!(state.record().is_none());
    }

    #[test]
    fn wait_until_index_publication_clean_is_immediate_when_already_clean() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let started = std::time::Instant::now();
        assert!(store.wait_until_index_publication_clean(std::time::Duration::from_secs(5)));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "a clean publication must not consume any of the wait budget"
        );
    }

    #[test]
    fn wait_until_index_publication_clean_times_out_on_a_persistent_marker() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        std::fs::write(crate::index_publication::marker_path(&db_path), b"1:1\n").unwrap();
        let started = std::time::Instant::now();
        assert!(!store.wait_until_index_publication_clean(std::time::Duration::from_millis(120)));
        assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    }

    #[test]
    fn wait_until_index_publication_clean_observes_marker_removal_without_the_condvar() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let marker = crate::index_publication::marker_path(&db_path);
        let store = GraphStore::open_or_create(&db_path).unwrap();
        std::fs::write(&marker, b"1:1\n").unwrap();

        // The remover touches ONLY the file. It never acquires or releases the
        // publication lease, so `index_publication_lease.available` is never
        // notified — which is precisely the situation of an out-of-process
        // writer. A condvar-based wait could not wake here.
        let remover = std::thread::spawn({
            let marker = marker.clone();
            move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                std::fs::remove_file(&marker).unwrap();
            }
        });
        assert!(
            store.wait_until_index_publication_clean(std::time::Duration::from_secs(10)),
            "the wait must observe a file-only clean transition"
        );
        assert_eq!(
            store.index_publication_waiter_count(),
            0,
            "a waiting reader must never register as a publication-lease waiter"
        );
        remover.join().unwrap();
    }

    #[test]
    fn an_interruptible_wait_abandons_the_budget_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        std::fs::write(crate::index_publication::marker_path(&db_path), b"1:1\n").unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(60));
                cancelled.store(true, Ordering::Release);
            });
            assert!(!store.wait_until_index_publication_clean_interruptible(
                std::time::Duration::from_secs(30),
                &|| cancelled.load(Ordering::Acquire)
            ));
        });
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a cancelled wait must not sleep out its whole budget"
        );
    }

    #[test]
    fn try_acquire_index_publication_lease_declines_a_held_lease() {
        let store = GraphStore::in_memory().unwrap();
        let held = store.acquire_index_publication_lease().unwrap();
        assert!(
            store
                .try_acquire_index_publication_lease()
                .unwrap()
                .is_none(),
            "a non-blocking acquire must decline rather than queue"
        );
        assert!(!store.index_publication_lease_is_unowned());
        drop(held);
        assert!(store.index_publication_lease_is_unowned());
        assert!(
            store
                .try_acquire_index_publication_lease()
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn publication_wait_diagnostics_repeat_at_thirty_second_boundaries() {
        use std::time::Duration;
        let mut next = Duration::from_secs(30);
        assert!(!GraphStore::wait_report_due(
            Duration::from_secs(29),
            &mut next
        ));
        assert!(GraphStore::wait_report_due(
            Duration::from_secs(30),
            &mut next
        ));
        assert!(!GraphStore::wait_report_due(
            Duration::from_secs(59),
            &mut next
        ));
        assert!(GraphStore::wait_report_due(
            Duration::from_secs(60),
            &mut next
        ));
        assert!(GraphStore::wait_report_due(
            Duration::from_secs(90),
            &mut next
        ));
    }

    #[test]
    fn publication_revision_and_owner_cover_the_entire_batch_lifetime() {
        let store = GraphStore::in_memory().unwrap();
        let before = store.index_publication_revision();
        let lease = store.acquire_index_publication_lease().unwrap();
        lease.set_operation("brain watcher batch");
        let owned = store.index_publication_revision();
        assert_ne!(before, owned);
        let (_, label, age) = store.index_publication_owner_snapshot().unwrap();
        assert_eq!(label, "brain watcher batch");
        assert_eq!(age, 0);
        drop(lease);
        assert_ne!(owned, store.index_publication_revision());
        assert!(store.index_publication_owner_snapshot().is_none());
    }

    /// nw-1018: a waiter whose abort flag turns true returns while the owner
    /// still holds publication, with its waiter registration undone.
    #[test]
    fn a_cancelled_publication_waiter_returns_while_the_owner_still_holds() {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open_or_create(&dir.path().join("test.lbug")).unwrap();
        let lease = store
            .try_acquire_index_publication_lease()
            .unwrap()
            .expect("the free store grants publication");
        let abort = std::sync::atomic::AtomicBool::new(false);
        let (returned, reaction) = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let started = std::time::Instant::now();
                let unowned = store.wait_until_index_publication_unowned_or(&|| {
                    abort.load(std::sync::atomic::Ordering::SeqCst)
                });
                (unowned, started.elapsed())
            });
            assert!(
                store.wait_for_index_publication_waiters(1, std::time::Duration::from_secs(10))
            );
            let cancelled_at = std::time::Instant::now();
            abort.store(true, std::sync::atomic::Ordering::SeqCst);
            // The owner is released only after the waiter returned or the
            // bound below passed, so a waiter that ignores the flag cannot
            // return before the owner lets go.
            while !waiter.is_finished()
                && cancelled_at.elapsed() < std::time::Duration::from_secs(2)
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let reaction = cancelled_at.elapsed();
            drop(lease);
            let (unowned, _) = waiter.join().unwrap();
            (unowned, reaction)
        });
        assert!(
            !returned,
            "an aborted wait reports that it did not get ownership"
        );
        assert!(
            reaction < std::time::Duration::from_secs(2),
            "the waiter returned {reaction:?} after the flag, not after the owner let go"
        );
        assert_eq!(store.index_publication_waiter_count(), 0);
    }

    /// nw-1018: only a cancellable waiter wakes in short slices; one without
    /// an abort sleeps until its next report is due, as before.
    #[test]
    fn only_a_cancellable_publication_waiter_wakes_in_short_slices() {
        let report = std::time::Duration::from_secs(30);
        assert_eq!(
            GraphStore::publication_wait_slice(false, report),
            report,
            "a waiter without an abort keeps the long wait"
        );
        assert_eq!(
            GraphStore::publication_wait_slice(true, report),
            std::time::Duration::from_millis(50)
        );
        let soon = std::time::Duration::from_millis(7);
        assert_eq!(GraphStore::publication_wait_slice(true, soon), soon);
    }

    #[test]
    fn wait_until_index_publication_unowned_is_immediate_when_free() {
        let store = GraphStore::in_memory().unwrap();
        store.wait_until_index_publication_unowned();
        assert!(store.index_publication_lease_is_unowned());
    }

    #[test]
    fn wait_until_index_publication_unowned_unblocks_when_the_owner_releases() {
        let store = std::sync::Arc::new(GraphStore::in_memory().unwrap());
        let held = store.acquire_index_publication_lease().unwrap();
        let waiter = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                store.wait_until_index_publication_unowned();
            })
        };
        assert!(
            store.wait_for_index_publication_waiters(1, std::time::Duration::from_secs(5)),
            "a yield waiter must register on the publication condvar"
        );
        drop(held);
        waiter.join().expect("yield waiter must unblock");
        assert!(store.index_publication_lease_is_unowned());
    }

    #[test]
    fn an_unavailable_generation_base_is_rederived_rather_than_added_to() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        // Marker present with NO `.generation` sidecar: the fail-closed load
        // takes `canonical = u64::MAX`, so `checked_add(2)` overflows and the
        // publication could never complete.
        std::fs::write(crate::index_publication::marker_path(&db_path), b"1:1\n").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        assert_eq!(store.graph_generation(), u64::MAX);

        let lease = store.acquire_index_publication_lease().unwrap();
        assert!(
            lease.preflight_generation().is_err(),
            "the u64::MAX arm must block publication before re-derivation"
        );
        let generation_path = PathBuf::from(format!("{}.generation", db_path.display()));
        assert_eq!(
            lease
                .rederive_unavailable_generation_base(&generation_path)
                .unwrap(),
            Some(0),
            "an unreadable sidecar re-derives to the same canonical 0 a clean open uses"
        );
        assert_eq!(store.graph_generation(), 1);
        lease.preflight_generation().unwrap();
        assert_eq!(
            lease
                .rederive_unavailable_generation_base(&generation_path)
                .unwrap(),
            None,
            "a usable base is left alone"
        );
    }

    #[test]
    fn rederivation_prefers_a_parseable_generation_sidecar_over_zero() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let generation_path = PathBuf::from(format!("{}.generation", db_path.display()));
        std::fs::write(crate::index_publication::marker_path(&db_path), b"1:1\n").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        assert_eq!(store.graph_generation(), u64::MAX);
        // The sidecar appears (or becomes readable) after the fail-closed open.
        std::fs::write(&generation_path, b"41").unwrap();
        let lease = store.acquire_index_publication_lease().unwrap();
        assert_eq!(
            lease
                .rederive_unavailable_generation_base(&generation_path)
                .unwrap(),
            Some(41)
        );
        assert_eq!(store.graph_generation(), 42);
        assert_eq!(lease.clean_generation().unwrap(), 43);
    }

    #[test]
    fn graph_generation_never_wraps_at_counter_exhaustion() {
        let store = GraphStore::in_memory().unwrap();
        store.graph_generation.store(u64::MAX, Ordering::Release);

        store.bump_graph_generation();

        assert_eq!(
            store.graph_generation(),
            u64::MAX,
            "generation exhaustion must never wrap to a reused value"
        );
    }

    #[test]
    fn batched_symbol_liveness_keeps_reinserted_vectors_and_retires_deleted_ones() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("batched-embeddings.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let mut touched: Vec<_> = (0..2048).map(|i| format!("absent/{i}.js")).collect();
        touched.push("src/it's-live.js".to_owned());
        touched.push("src/deleted.js".to_owned());
        let candidates = ["symbol:current".to_owned(), "symbol:deleted".to_owned()];
        assert_eq!(
            store
                .tombstone_deleted_symbol_embeddings("repo:target", &touched, &candidates)
                .unwrap(),
            0
        );

        // Graph state after replacing a file and reinserting one of its old
        // symbol UIDs. A foreign repo can use exactly the same relative path.
        {
            let conn = store.conn().unwrap();
            conn.query(
                "CREATE (:Symbol {uid: 'symbol:current', repo_uid: 'repo:target', file_path: \"src/it's-live.js\"}),
                        (:Symbol {uid: 'symbol:foreign', repo_uid: 'repo:foreign', file_path: \"src/it's-live.js\"})",
            )
            .unwrap();
        }
        assert_eq!(
            store
                .symbol_uids_for_files("repo:target", &touched)
                .unwrap(),
            std::collections::HashSet::from(["symbol:current".to_owned()])
        );
        store.set_embedding_metadata("test-model", 2).unwrap();
        for uid in ["symbol:current", "symbol:deleted", "symbol:foreign"] {
            assert!(store.add_embedding(uid, vec![1.0, 0.0]));
        }
        store.flush_embedding_index().unwrap();
        assert_eq!(
            store
                .tombstone_deleted_symbol_embeddings("repo:target", &touched, &candidates)
                .unwrap(),
            1
        );
        drop(store);

        let store = GraphStore::open_or_create(&db).unwrap();
        assert!(store.has_embedding("symbol:current"));
        assert!(store.has_embedding("symbol:foreign"));
        assert!(!store.has_embedding("symbol:deleted"));
    }

    #[test]
    fn embedding_reconciliation_preserves_typed_legacy_retirement_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let mut legacy_path = db_path.as_os_str().to_owned();
        legacy_path.push(".embeddings");
        let legacy_path = std::path::PathBuf::from(legacy_path);
        std::fs::create_dir(&legacy_path).unwrap();

        let result = store.reconcile_embedding_index_stages().unwrap();

        assert!(result.canonical_persistence.is_ok());
        assert!(result.legacy_retirement.unwrap().is_err());
    }

    #[test]
    fn embedding_reconciliation_surfaces_durable_legacy_retirement_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let legacy_path = GraphStore::embedding_sidecar_json_for(&db_path);
        std::fs::write(&legacy_path, b"legacy").unwrap();

        let result = crate::durable_sidecar::with_test_fault(
            crate::durable_sidecar::TestFault::Remove,
            || store.reconcile_embedding_index_stages(),
        )
        .unwrap();

        assert!(result.canonical_persistence.is_ok());
        let retirement = result.legacy_retirement.unwrap().unwrap_err();
        assert!(retirement.to_string().contains("legacy embedding sidecar"));
        assert!(
            legacy_path.exists(),
            "failed retirement must preserve fallback"
        );
    }

    /// nw-204. The ordering invariant `compact-embeddings` depends on:
    /// compaction alone reclaims NOTHING when the orphans were never
    /// tombstoned, which is the state of every brain that predates the fix —
    /// exactly the brains the command exists for. Reconcile must run first.
    ///
    /// Without this, dropping or reordering the reconcile would leave a
    /// command that exits 0, prints a reclaim summary, and does nothing.
    #[test]
    fn compaction_reclaims_nothing_until_orphans_are_tombstoned() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_metadata("test-model", 2).unwrap();
        // No graph nodes are inserted, so both vectors are orphans — but
        // nothing has tombstoned them yet.
        assert!(store.add_embedding("symbol:orphan-a", vec![1.0, 0.0]));
        assert!(store.add_embedding("symbol:orphan-b", vec![0.0, 1.0]));
        store.flush_embedding_index().unwrap();

        let before = store.embedding_index_occupancy();
        assert_eq!(before.stored, 2);
        assert_eq!(
            before.tombstoned, 0,
            "precondition: the orphans must be untombstoned, as on a pre-fix brain"
        );

        // Compaction on its own.
        store.compact_embedding_index().unwrap();
        let after_compact_only = store.embedding_index_occupancy();
        assert_eq!(
            after_compact_only.stored, 2,
            "compaction alone must not reclaim untombstoned orphans"
        );

        // Reconcile first, then compact — the order the command uses.
        assert_eq!(store.reconcile_embedding_index().unwrap(), 2);
        store.compact_embedding_index().unwrap();
        let after = store.embedding_index_occupancy();
        // Also pins the all-dead case, which this test originally caught:
        // `compact_embedding_index` guarded on `is_empty()`, i.e. `len() == 0`,
        // which counts only LIVE vectors — so an index whose rows were ALL
        // tombstoned reported itself empty and returned early on the maximum-
        // reclaim case, stranding every dead row on disk.
        assert_eq!(after.stored, 0);
        assert_eq!(after.tombstoned, 0, "compaction must clear the tombstones");
        assert!(!store.has_embedding("symbol:orphan-a"));
        assert!(!store.has_embedding("symbol:orphan-b"));
    }

    #[test]
    fn embedding_reconciliation_persists_deletion_of_the_last_vector() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_metadata("test-model", 2).unwrap();
        assert!(store.add_embedding("symbol:stale", vec![1.0, 0.0]));
        store.flush_embedding_index().unwrap();

        assert_eq!(store.reconcile_embedding_index().unwrap(), 1);
        assert!(!store.has_embedding("symbol:stale"));
        drop(store);

        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        assert!(!reopened.has_embedding("symbol:stale"));
    }

    /// nw-204. An empty index must report a 0.0 tombstone ratio, not 100% dead.
    /// Reporting `0/0` as fully dead would trip the compaction threshold on
    /// every fresh brain and make status alarm about nothing.
    #[test]
    fn tombstone_ratio_is_zero_for_an_empty_index() {
        let empty = EmbeddingIndexOccupancy {
            live: 0,
            tombstoned: 0,
            stored: 0,
        };
        assert_eq!(empty.tombstone_ratio(), 0.0);

        let healthy = EmbeddingIndexOccupancy {
            live: 100,
            tombstoned: 0,
            stored: 100,
        };
        assert_eq!(healthy.tombstone_ratio(), 0.0);

        let half_dead = EmbeddingIndexOccupancy {
            live: 50,
            tombstoned: 50,
            stored: 100,
        };
        assert_eq!(half_dead.tombstone_ratio(), 0.5);
    }

    #[test]
    fn embedding_flush_rejects_a_non_file_base_before_appending_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_metadata("test-model", 2).unwrap();
        assert!(store.add_embedding("symbol:stale", vec![1.0, 0.0]));
        let embedding_path = store.embedding_sidecar_path().unwrap();
        std::fs::create_dir(&embedding_path).unwrap();

        let error = store.flush_embedding_index().unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }

    #[test]
    fn graph_vector_search_returns_corrupt_artifact_error_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_metadata("test-model", 2).unwrap();
        assert!(store.add_embedding("symbol:live", vec![1.0, 0.0]));
        store.flush_embedding_index().unwrap();
        let embedding_path = store.embedding_sidecar_path().unwrap();
        drop(store);

        let mut bytes = std::fs::read(&embedding_path).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        std::fs::write(&embedding_path, bytes).unwrap();

        let reopened = GraphStore::open_read_only(&db_path).unwrap();
        assert!(matches!(
            reopened.try_vector_search(&[1.0, 0.0], 1),
            Err(StoreError::EmbeddingArtifactCorrupt)
        ));
    }

    #[test]
    fn unreadable_embedding_identity_degrades_only_semantic_operations() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_metadata("verified-model", 2).unwrap();
        assert!(store.add_embedding("symbol:old-space", vec![1.0, 0.0]));
        store.flush_embedding_index().unwrap();
        let embedding_path = store.embedding_sidecar_path().unwrap();
        assert!(embedding_path.is_file());

        // Model an interrupted/manual metadata edit at the durable boundary.
        // Reopening must not reinterpret this row as an unconfigured semantic
        // space, because that would permit vectors from an unrelated model.
        let conn = store.conn().unwrap();
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $key}) SET m.value = $value")
            .unwrap();
        conn.execute(
            &mut statement,
            vec![
                ("key", lbug::Value::String("embedding".to_string())),
                ("value", lbug::Value::String("{not-json".to_string())),
            ],
        )
        .unwrap();
        drop(conn);
        drop(store);

        let degraded = GraphStore::open(&db_path).unwrap();
        let identity_error = degraded
            .embedding_identity_error()
            .expect("malformed durable metadata must be a typed degradation");
        assert!(identity_error.contains("embedding identity is unreadable"));
        assert!(degraded.get_embedding_metadata().is_err());
        assert!(!degraded.add_embedding("symbol:rejected", vec![1.0, 0.0]));
        assert!(!degraded.add_embedding_with_force(
            "symbol:force-cannot-bypass",
            vec![1.0, 0.0],
            "replacement-model",
            true,
        ));
        assert!(degraded.try_vector_search(&[1.0, 0.0], 1).is_err());
        assert!(degraded.flush_embedding_index().is_err());

        // Graph/lexical capability remains available while semantic identity
        // awaits explicit repair.
        assert!(
            degraded
                .hybrid_search(
                    "no-match",
                    None,
                    None,
                    10,
                    &crate::ranking::SeedResolutionConfig::default(),
                )
                .unwrap()
                .is_empty()
        );

        assert_eq!(
            degraded
                .reset_embedding_space_for_identity_repair()
                .unwrap(),
            1
        );
        assert_eq!(degraded.embedding_identity_error(), None);
        assert_eq!(degraded.get_embedding_pipeline().unwrap(), None);
        assert_eq!(degraded.embedding_count(), 0);
        assert!(!embedding_path.exists());

        degraded
            .set_embedding_metadata("verified-replacement", 2)
            .unwrap();
        assert!(degraded.add_embedding("symbol:accepted-after-explicit-repair", vec![1.0, 0.0],));
        drop(degraded);

        let repaired = GraphStore::open(&db_path).unwrap();
        repaired.require_verified_embedding_identity().unwrap();
        assert_eq!(
            repaired.get_embedding_pipeline().unwrap().unwrap().model_id,
            "verified-replacement"
        );
    }

    #[test]
    fn forced_pipeline_switch_publishes_a_complete_base_that_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pipeline-switch.lbug");
        let first = nestweaver_schema::EmbeddingPipelineV2::external("provider", "model-a", 2);
        let second = nestweaver_schema::EmbeddingPipelineV2::external("provider", "model-b", 2);
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_pipeline(&first).unwrap();
        assert!(store.add_embedding_with_pipeline(
            "symbol:old-space",
            vec![1.0, 0.0],
            &first,
            false,
        ));
        store.flush_embedding_index().unwrap();

        store.reset_embedding_force_guard();
        assert!(store.add_embedding_with_pipeline(
            "symbol:new-space",
            vec![0.0, 1.0],
            &second,
            true,
        ));
        assert!(!store.has_embedding("symbol:old-space"));
        store.set_embedding_pipeline(&second).unwrap();
        store.flush_embedding_index().unwrap();
        drop(store);

        let reopened = GraphStore::open_read_only(&db_path).unwrap();
        assert_eq!(reopened.get_embedding_pipeline().unwrap(), Some(second));
        assert!(reopened.has_embedding("symbol:new-space"));
        assert!(
            !reopened.has_embedding("symbol:old-space"),
            "the old semantic space must not reappear after publication"
        );
    }

    #[test]
    fn flush_refuses_vectors_whose_producer_differs_from_database_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pipeline-mismatch.lbug");
        let first = nestweaver_schema::EmbeddingPipelineV2::external("provider", "model-a", 2);
        let second = nestweaver_schema::EmbeddingPipelineV2::external("provider", "model-b", 2);
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_pipeline(&first).unwrap();
        assert!(store.add_embedding_with_pipeline(
            "symbol:old-space",
            vec![1.0, 0.0],
            &first,
            false,
        ));
        store.flush_embedding_index().unwrap();
        let sidecar = store.embedding_sidecar_path().unwrap();
        let original_base = std::fs::read(&sidecar).unwrap();

        store.reset_embedding_force_guard();
        assert!(store.add_embedding_with_pipeline(
            "symbol:new-space",
            vec![0.0, 1.0],
            &second,
            true,
        ));
        let error = store
            .flush_embedding_index()
            .expect_err("stale database metadata must block vector persistence");
        assert!(
            error
                .to_string()
                .contains("does not match persisted database fingerprint"),
            "unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            original_base,
            "a rejected flush must leave the authoritative base untouched"
        );
        drop(store);

        let reopened = GraphStore::open_read_only(&db_path).unwrap();
        assert_eq!(reopened.get_embedding_pipeline().unwrap(), Some(first));
        assert!(reopened.has_embedding("symbol:old-space"));
        assert!(!reopened.has_embedding("symbol:new-space"));
    }

    #[test]
    fn read_only_identity_repair_refuses_before_touching_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("read-only-repair.lbug");
        let pipeline = nestweaver_schema::EmbeddingPipelineV2::external("provider", "model-a", 2);
        let writer = GraphStore::open_or_create(&db_path).unwrap();
        writer.set_embedding_pipeline(&pipeline).unwrap();
        assert!(writer.add_embedding_with_pipeline(
            "symbol:preserved",
            vec![1.0, 0.0],
            &pipeline,
            false,
        ));
        writer.flush_embedding_index().unwrap();
        let sidecar = writer.embedding_sidecar_path().unwrap();
        let original_base = std::fs::read(&sidecar).unwrap();
        drop(writer);

        let read_only = GraphStore::open_read_only(&db_path).unwrap();
        let error = read_only
            .reset_embedding_space_for_identity_repair()
            .expect_err("a read-only handle must not repair semantic identity");
        assert!(error.to_string().contains("requires a read-write store"));
        assert_eq!(std::fs::read(&sidecar).unwrap(), original_base);
        assert_eq!(
            read_only.get_embedding_pipeline().unwrap(),
            Some(pipeline.clone())
        );
        assert!(read_only.has_embedding("symbol:preserved"));
        drop(read_only);

        let reopened = GraphStore::open_read_only(&db_path).unwrap();
        assert_eq!(reopened.get_embedding_pipeline().unwrap(), Some(pipeline));
        assert!(reopened.has_embedding("symbol:preserved"));
    }

    #[test]
    fn snapshot_embedding_lease_serializes_metadata_updates() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        store.set_embedding_metadata("model-a", 3).unwrap();
        assert!(store.add_embedding("symbol:a", vec![1.0, 0.0, 0.0]));

        let staged = dir.path().join("snapshot-embeddings.bin");
        let lease = store.stage_embeddings_for_snapshot(&staged).unwrap();
        assert_eq!(lease.state().model_id, "model-a");
        assert_eq!(lease.state().dimension, 3);
        assert_eq!(lease.state().count, 1);

        let updater = Arc::clone(&store);
        let (completed_tx, completed_rx) = mpsc::channel();
        let join = std::thread::spawn(move || {
            updater.set_embedding_metadata("model-b", 3).unwrap();
            completed_tx.send(()).unwrap();
        });

        assert!(
            completed_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "metadata update must wait while snapshot owns the embedding lease"
        );
        assert_eq!(
            store.get_embedding_metadata().unwrap(),
            Some(("model-a".to_string(), 3)),
            "snapshot lease must retain a coherent database/vector fingerprint"
        );

        drop(lease);
        completed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("metadata update should complete once snapshot releases the lease");
        join.join().unwrap();
        assert_eq!(
            store.get_embedding_metadata().unwrap(),
            Some(("model-b".to_string(), 3))
        );
    }
}

#[cfg(test)]
mod hardened_config_tests {
    /// nw-265. The test this replaces set `NESTWEAVER_LBUG_MAX_THREADS=4`
    /// mid-run and asserted only "no panic" — buying weak coverage at the cost
    /// of disarming a crash mitigation process-wide, because since nw-240 every
    /// store open in the binary reads that key. The bound must be latched at
    /// first read so a later mutation cannot reach an open.
    ///
    /// This test can FAIL when the property is broken: revert
    /// `bounded_system_config` to `env_u64("NESTWEAVER_LBUG_MAX_THREADS")` and
    /// the two reads below differ.
    #[test]
    fn the_thread_bound_is_latched_and_a_later_mutation_cannot_reach_an_open() {
        let first = super::engine_max_threads();
        // SAFETY: the value is latched, so this cannot reach an open — which is
        // precisely what the assertion below proves. The key is restored
        // immediately either way.
        unsafe { std::env::set_var("NESTWEAVER_LBUG_MAX_THREADS", "64") };
        let after = super::engine_max_threads();
        unsafe { std::env::remove_var("NESTWEAVER_LBUG_MAX_THREADS") };

        assert_eq!(
            first, after,
            "the engine thread bound was re-read after the process started; any \
             store opened after that mutation runs the parallel scan pool the \
             nw-240 crash mitigation removes"
        );
    }

    /// The property the old test was reaching for, without mutating a global:
    /// the parse helper tolerates every override shape. No env, no race, no UB.
    #[test]
    fn a_malformed_thread_bound_falls_back_to_the_default_rather_than_panicking() {
        assert_eq!(super::parse_max_threads(None), 1);
        assert_eq!(super::parse_max_threads(Some("not-a-number")), 1);
        assert_eq!(super::parse_max_threads(Some("")), 1);
        assert_eq!(super::parse_max_threads(Some(" 4 ")), 4);
        assert_eq!(super::parse_max_threads(Some("4")), 4);
    }

    /// The remaining two keys are read in `hardened_system_config` only, which
    /// `open_read_only` and `in_memory` do not call — so their blast radius is
    /// the write path, not every open. Proving the helper survives each
    /// override shape needs no env mutation at all now that the one key that
    /// DID leak is latched.
    #[test]
    fn the_hardened_config_builds_under_every_override_shape() {
        let _default = super::hardened_system_config();
        let _bounded = super::bounded_system_config();
    }
}

/// nw-241 / nw-240: every open must bound its address-space reservation.
#[cfg(test)]
mod address_space_bound_tests {
    use super::GraphStore;

    /// lbug's default is 8 TiB per open. The bound has to be far enough below
    /// that concurrent opens cannot exhaust the address space, and far enough
    /// above any real graph that nobody hits it.
    /// The behavioural half, and the one that would have caught this: many
    /// concurrent opens must succeed. At 8 TiB per open this exhausts the
    /// address space and fails with `Buffer manager exception: Mmap for size
    /// 8796093022208 failed` — on whichever unrelated test happened to be
    /// running, which is why it read as a snapshot bug for so long.
    ///
    /// `in_memory` is deliberately the subject: it was one of the two paths
    /// that took a bare `SystemConfig::default()` (nw-240), and it needs no
    /// fixture on disk.
    #[test]
    fn many_concurrent_opens_do_not_exhaust_the_address_space() {
        // 64 x 8 TiB would be 512 TiB — beyond a 64-bit user address space.
        // 64 x the bound is comfortably inside it.
        let stores: Vec<GraphStore> = (0..64)
            .map(|i| {
                GraphStore::in_memory().unwrap_or_else(|error| panic!("open {i} failed: {error}"))
            })
            .collect();

        assert_eq!(stores.len(), 64, "all opens must be held simultaneously");
    }
}

/// nw-246: the database owns its instance identity.
#[cfg(test)]
mod data_instance_identity_tests {
    use super::GraphStore;

    fn store(dir: &std::path::Path) -> GraphStore {
        GraphStore::open_or_create(&dir.join("t.lbug")).unwrap()
    }

    /// Established once, then immutable. A later caller proposing a DIFFERENT
    /// instance gets the recorded one back rather than overwriting it — the
    /// same discipline `initialize_publication_identity` uses for brain_uuid,
    /// and the reason a change of default cannot silently re-identify data.
    #[test]
    fn the_first_instance_recorded_is_the_one_that_sticks() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());

        assert_eq!(
            store.ensure_data_instance_id("2051a9da").unwrap(),
            "2051a9da"
        );
        assert_eq!(
            store.ensure_data_instance_id("default").unwrap(),
            "2051a9da",
            "a later proposal must not overwrite the identity the data was written under"
        );
        assert_eq!(
            store.data_instance_id().unwrap().as_deref(),
            Some("2051a9da")
        );
    }

    /// It has to survive reopen, or it is a cache rather than an identity.
    #[test]
    fn the_recorded_instance_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = store(dir.path());
            store.ensure_data_instance_id("2051a9da").unwrap();
        }
        let reopened = GraphStore::open(&dir.path().join("t.lbug")).unwrap();
        assert_eq!(
            reopened.data_instance_id().unwrap().as_deref(),
            Some("2051a9da")
        );
    }

    /// A disagreeing request is REFUSED, naming both values — the answer every
    /// comparable system gives (PostgreSQL system_identifier, Terraform state
    /// lineage, Kafka cluster.id, etcd). An error the operator cannot act on is
    /// barely better than the silent fork.
    #[test]
    fn a_disagreeing_instance_is_refused_and_names_both() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.ensure_data_instance_id("2051a9da").unwrap();

        let error = store
            .assert_data_instance_id("default")
            .expect_err("a disagreeing instance must be refused");
        let rendered = error.to_string();

        assert!(
            rendered.contains("2051a9da"),
            "must name the recorded instance: {rendered}"
        );
        assert!(
            rendered.contains("default"),
            "must name the requested one: {rendered}"
        );
        assert!(
            rendered.contains("FORK"),
            "must say what would happen: {rendered}"
        );
    }

    /// The counterweight: agreement must be silent. A guard that refused
    /// everything would pass the test above while making the tool unusable.
    #[test]
    fn an_agreeing_instance_passes_silently() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.ensure_data_instance_id("2051a9da").unwrap();

        store.assert_data_instance_id("2051a9da").unwrap();
        // And a database with no recorded identity cannot object to anything.
        let fresh = GraphStore::open_or_create(&dir.path().join("fresh.lbug")).unwrap();
        fresh.assert_data_instance_id("anything").unwrap();
    }

    /// D2: `ensure_data_instance_id` opened a write transaction on every
    /// call, even when the id was already recorded. LadybugDB allows one write
    /// transaction at a time, so that idle no-op collided with whichever gated
    /// writer held one (the vault watcher, on 10-15) and killed it.
    #[test]
    fn an_already_recorded_instance_opens_no_write_transaction() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let writes = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let sink = Arc::clone(&writes);
        store.set_write_observer(Some(Arc::new(move |what| sink.lock().unwrap().push(what))));

        store.ensure_data_instance_id("2051a9da").unwrap();
        assert!(
            !writes.lock().unwrap().is_empty(),
            "the observer must see the first, real write"
        );
        writes.lock().unwrap().clear();

        for proposed in ["2051a9da", "default"] {
            assert_eq!(store.ensure_data_instance_id(proposed).unwrap(), "2051a9da");
        }
        assert_eq!(
            *writes.lock().unwrap(),
            Vec::<&str>::new(),
            "a recorded id must be answered without a write transaction"
        );
        store.set_write_observer(None);
    }

    #[test]
    fn begin_write_classification_ignores_read_only_transactions() {
        assert!(super::statement_begins_write_transaction(
            "BEGIN TRANSACTION"
        ));
        assert!(super::statement_begins_write_transaction(
            " begin transaction;"
        ));
        assert!(!super::statement_begins_write_transaction(
            "BEGIN TRANSACTION READ ONLY"
        ));
        assert!(!super::statement_begins_write_transaction("COMMIT"));
        assert!(!super::statement_begins_write_transaction(
            "MATCH (n) RETURN n.begin"
        ));
    }

    /// An empty instance is not an identity. Recording one would make every
    /// later comparison pass vacuously.
    #[test]
    fn an_empty_instance_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());

        assert!(store.ensure_data_instance_id("   ").is_err());
        assert!(store.data_instance_id().unwrap().is_none());
    }
}

/// Coverage for the defect class the 8.0.1 upgrade regression belongs to: a
/// column added to `CREATE TABLE` reaches fresh databases, an `ALTER TABLE`
/// beside it is supposed to reach upgraded ones, and NO test ever opened an
/// upgraded one — so a migration that had never worked looked exactly like a
/// migration that always had. Every test here opens an old-shaped database.
#[cfg(test)]
mod schema_migration_tests {
    use super::{COLUMN_MIGRATIONS, GraphStore, bounded_system_config, is_column_already_present};
    use crate::{acquire_db_namespace_lease, acquire_db_write_lease};

    /// Column names of `table`, read straight from the catalog.
    fn columns(path: &std::path::Path, table: &str) -> Vec<String> {
        let db = lbug::Database::new(path, bounded_system_config()).unwrap();
        let conn = crate::db::StoreConnection::unguarded(lbug::Connection::new(&db).unwrap());
        GraphStore::table_columns(&conn, table).unwrap_or_default()
    }

    /// Run DDL against a closed database.
    ///
    /// Fixtures built here model a previous NestWeaver release on the SAME
    /// storage engine: the schema is old, the engine format is current, so the
    /// engine-format sidecar is written. (The engine-format refusal has its own
    /// tests; these are about column migrations.)
    fn run(path: &std::path::Path, statements: &[String]) {
        {
            let db = lbug::Database::new(path, bounded_system_config()).unwrap();
            let conn = crate::db::StoreConnection::unguarded(lbug::Connection::new(&db).unwrap());
            for statement in statements {
                conn.query(statement)
                    .unwrap_or_else(|error| panic!("{statement}: {error}"));
            }
        }
        // Both halves of the engine-format claim, as a create by this engine
        // records them.
        {
            let db = lbug::Database::new(path, bounded_system_config()).unwrap();
            super::stamp_engine_format_marker(&db).unwrap();
        }
        crate::engine_format::write_sidecar(path).unwrap();
    }

    fn rows(conn: &crate::db::StoreConnection<'_>, query: &str) -> Vec<Vec<lbug::Value>> {
        let result = conn.query(query).unwrap_or_else(|e| panic!("{query}: {e}"));
        result.collect()
    }

    /// Build a database in the shape a PREVIOUS release left behind: the whole
    /// current schema, minus every column `COLUMN_MIGRATIONS` declares.
    ///
    /// Reconstructed from the catalog of a fresh database rather than from a
    /// checked-in fixture or a literal copy of the old DDL, so it cannot drift
    /// as the schema grows — a column added to `CREATE TABLE` and to
    /// `COLUMN_MIGRATIONS` is automatically covered here too.
    ///
    /// Reconstructing rather than `ALTER TABLE ... DROP`-ing is not a stylistic
    /// choice. Altering a NODE table that has zero rows — `DROP` or `ADD`
    /// alike — leaves lbug 0.19.1 unable to reopen the database at all
    /// (`hash_index.cpp:497`, `hashIndexStorageInfo.overflowHeaderPage ==
    /// INVALID_PAGE_IDX`; a `DASSERT`, live in debug and relwithdebinfo builds
    /// and compiled out of release), and a database straight from
    /// `GraphStore::create` has no rows in it anywhere. So the downgrade is
    /// built forwards, and the node tables a migration touches are seeded.
    fn build_old_schema_database(path: &std::path::Path) {
        let reference = tempfile::tempdir().unwrap();
        let reference_path = reference.path().join("reference.lbug");
        drop(GraphStore::create(&reference_path).unwrap());

        // Scoped: the reference database must be CLOSED before the old-shaped
        // one is written. Holding both open at once leaves the second
        // unopenable in lbug 0.19.1 (`hash_index.cpp:497`).
        let ddl = {
            let db = lbug::Database::new(&reference_path, bounded_system_config()).unwrap();
            let conn = crate::db::StoreConnection::unguarded(lbug::Connection::new(&db).unwrap());

            let tables: Vec<(String, String)> = rows(&conn, "CALL SHOW_TABLES() RETURN *")
                .iter()
                .map(|row| {
                    (
                        crate::read::extract_string(row, 1).unwrap(),
                        crate::read::extract_string(row, 2).unwrap(),
                    )
                })
                .collect();

            let omitted = |table: &str, column: &str| {
                COLUMN_MIGRATIONS
                    .iter()
                    .any(|migration| migration.table == table && migration.column == column)
            };

            // Properties, minus anything a migration is responsible for adding.
            let properties = |table: &str| -> (Vec<String>, Option<String>) {
                let mut columns = Vec::new();
                let mut primary_key = None;
                for row in rows(&conn, &format!("CALL TABLE_INFO('{table}') RETURN *")) {
                    let name = crate::read::extract_string(&row, 1).unwrap();
                    let ty = crate::read::extract_string(&row, 2).unwrap();
                    if matches!(row.get(4), Some(lbug::Value::Bool(true))) {
                        primary_key = Some(name.clone());
                    }
                    if !omitted(table, &name) {
                        columns.push(format!("{name} {ty}"));
                    }
                }
                (columns, primary_key)
            };

            // Node tables first: rel tables name them in FROM/TO.
            let mut ddl = Vec::new();
            let mut seeds = Vec::new();
            for (table, kind) in tables.iter().filter(|(_, kind)| kind == "NODE") {
                let (columns, primary_key) = properties(table);
                assert!(kind == "NODE");
                let primary_key = primary_key.unwrap_or_else(|| {
                    panic!("node table {table} has no primary key in TABLE_INFO")
                });
                ddl.push(format!(
                    "CREATE NODE TABLE {table}({}, PRIMARY KEY({primary_key}))",
                    columns.join(", ")
                ));
                // Seed one row into every node table a migration touches, per
                // the lbug empty-node-table note above. This is also the more
                // faithful fixture: a real upgraded database has repos,
                // symbols and notes in it. Rel tables need no seed — they are
                // unaffected, empty or not.
                if COLUMN_MIGRATIONS
                    .iter()
                    .any(|migration| migration.table == table)
                {
                    seeds.push(format!(
                        "CREATE (:{table} {{{primary_key}: 'seed-{table}'}})"
                    ));
                }
            }
            for (table, _) in tables.iter().filter(|(_, kind)| kind == "REL") {
                let connection = rows(&conn, &format!("CALL SHOW_CONNECTION('{table}') RETURN *"));
                let Some(pair) = connection.first() else {
                    continue;
                };
                let from = crate::read::extract_string(pair, 0).unwrap();
                let to = crate::read::extract_string(pair, 1).unwrap();
                let (columns, _) = properties(table);
                let mut parts = vec![format!("FROM {from} TO {to}")];
                parts.extend(columns);
                ddl.push(format!("CREATE REL TABLE {table}({})", parts.join(", ")));
            }
            ddl.extend(seeds);
            ddl
        };

        run(path, &ddl);
    }

    /// THE regression test. Open a previous release's database the way the CLI
    /// read path opens one, and require every declared column back.
    ///
    /// Covers all of `COLUMN_MIGRATIONS`, not just the two columns the 8.0.1
    /// bug reported: the answer to "where else does this need to hold?" is
    /// every migration site, and a list-driven test cannot drift from the list.
    ///
    /// Before the fix this failed on all 24 columns. `open_read_only` — which
    /// `open_store` funnels every CLI read command through — never called
    /// `init_schema` at all, so no migration ever ran on the one path that
    /// needed them, and `search`/`dead-code` died on "Binder exception: Cannot
    /// find property visibility for s".
    #[test]
    fn an_old_schema_database_gains_every_migrated_column_on_a_read_only_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.lbug");
        build_old_schema_database(&path);

        for migration in COLUMN_MIGRATIONS {
            assert!(
                !columns(&path, migration.table).contains(&migration.column.to_string()),
                "the reconstructed old database already has {}.{}; the test would \
                 pass vacuously",
                migration.table,
                migration.column
            );
        }

        drop(GraphStore::open_read_only(&path).unwrap());

        for migration in COLUMN_MIGRATIONS {
            assert!(
                columns(&path, migration.table).contains(&migration.column.to_string()),
                "{}.{} was not added by a read-only open of an upgraded database",
                migration.table,
                migration.column
            );
        }
    }

    /// A read-only convenience open may migrate only after taking the same
    /// shared namespace authority as every other database writer. Restore's
    /// exclusive namespace therefore makes the migration stand down without
    /// making ordinary reads unavailable.
    #[test]
    fn an_exclusive_namespace_prevents_read_only_schema_ddl() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        let path = data_dir.join("old.lbug");
        build_old_schema_database(&path);

        let namespace = acquire_db_namespace_lease(&data_dir).unwrap();
        let store = GraphStore::open_read_only(&path)
            .expect("schema contention must not make compatible old-schema reads unavailable");
        assert!(
            !GraphStore::missing_migration_columns(&store.conn().unwrap()).is_empty(),
            "read-only open performed DDL without shared namespace authority"
        );
        drop(store);
        drop(namespace);

        assert!(
            COLUMN_MIGRATIONS.iter().any(|migration| {
                !columns(&path, migration.table).contains(&migration.column.to_string())
            }),
            "the exclusive namespace must leave the catalog unchanged"
        );
    }

    #[test]
    fn a_strict_read_only_open_never_migrates_the_bytes_it_is_inspecting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.lbug");
        build_old_schema_database(&path);

        let store = GraphStore::open_read_only_without_migration(&path).unwrap();
        assert!(
            !GraphStore::missing_migration_columns(&store.conn().unwrap()).is_empty(),
            "strict verification must observe, not rewrite, an old schema"
        );
        drop(store);
        assert!(
            COLUMN_MIGRATIONS.iter().any(|migration| {
                !columns(&path, migration.table).contains(&migration.column.to_string())
            }),
            "strict verification changed the on-disk catalog"
        );
    }

    #[test]
    fn a_borrowed_exact_authority_migrates_but_a_sibling_authority_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        let path = data_dir.join("old.lbug");
        build_old_schema_database(&path);

        let sibling_path = data_dir.join("sibling.lbug");
        let sibling = acquire_db_write_lease(&sibling_path).unwrap();
        let error = match GraphStore::open_read_only_with_authority(&path, &sibling) {
            Ok(_) => panic!("a sibling authority must not authorize schema DDL"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("does not cover database"),
            "a sibling authority must be rejected explicitly: {error}"
        );
        drop(sibling);

        let authority = acquire_db_write_lease(&path).unwrap();
        let store = GraphStore::open_read_only_with_authority(&path, &authority).unwrap();
        assert!(
            GraphStore::missing_migration_columns(&store.conn().unwrap()).is_empty(),
            "the exact borrowed authority must cover the complete DDL migration"
        );
    }

    #[cfg(unix)]
    #[test]
    fn borrowed_read_only_migration_restores_legacy_writer_exclusion() {
        use std::os::unix::io::AsRawFd as _;

        const CHILD_ENV: &str = "NW_TEST_PROBE_MIGRATION_POSIX_DB_LOCK";
        if let Some(path) = std::env::var_os(CHILD_ENV) {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            lock.l_start = 0;
            lock.l_len = 0;
            let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
            if result == 0 {
                println!("migration-posix-lock-free");
            } else {
                let error = std::io::Error::last_os_error();
                assert!(
                    error
                        .raw_os_error()
                        .is_some_and(|code| code == libc::EACCES || code == libc::EAGAIN),
                    "unexpected POSIX lock error: {error}"
                );
                println!("migration-posix-lock-held");
            }
            return;
        }

        let probe = |path: &std::path::Path| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "db::schema_migration_tests::borrowed_read_only_migration_restores_legacy_writer_exclusion",
                    "--nocapture",
                ])
                .env(CHILD_ENV, path)
                .output()
                .unwrap()
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.lbug");
        build_old_schema_database(&path);
        let authority = acquire_db_write_lease(&path).unwrap();

        // Prove the child assertion is sensitive: an unrelated same-inode
        // close really does release the process-scoped compatibility lock,
        // and a strict read-only handle does not replace it on this path.
        let descriptor = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        drop(descriptor);
        let strict = GraphStore::open_read_only_without_migration(&path).unwrap();
        let before = probe(&path);
        assert!(before.status.success());
        assert!(
            String::from_utf8_lossy(&before.stdout).contains("migration-posix-lock-free"),
            "control did not observe the released POSIX lock: {}",
            String::from_utf8_lossy(&before.stdout)
        );
        drop(strict);

        let migrated = GraphStore::open_read_only_with_authority(&path, &authority).unwrap();
        let after = probe(&path);
        assert!(after.status.success());
        assert!(
            String::from_utf8_lossy(&after.stdout).contains("migration-posix-lock-held"),
            "borrowed migration returned without restoring legacy-writer exclusion: {}",
            String::from_utf8_lossy(&after.stdout)
        );
        drop(migrated);
        drop(authority);
    }

    /// The same database opened read-WRITE must recover too. `open` does run
    /// `init_schema`, so this pins the ordering fix: `Note.frontmatter_raw` was
    /// issued ~160 lines before `CREATE NODE TABLE Note` existed in the same
    /// function, and would have failed with "Table Note does not exist" here.
    #[test]
    fn an_old_schema_database_gains_every_migrated_column_on_a_read_write_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.lbug");
        build_old_schema_database(&path);

        drop(GraphStore::open(&path).unwrap());

        for migration in COLUMN_MIGRATIONS {
            assert!(
                columns(&path, migration.table).contains(&migration.column.to_string()),
                "{}.{} was not added by a read-write open of an upgraded database",
                migration.table,
                migration.column
            );
        }
    }

    /// The reported symptom, end to end: an 8.0.0-shaped `Symbol` table with a
    /// row in it, read back through a query that names the new column.
    ///
    /// Dropping and re-adding a column is not quite the same as never having
    /// had one, so this builds the old table shape literally and puts data in
    /// it — the pre-existing row must survive the migration and read back as
    /// the declared default.
    #[test]
    fn a_symbol_written_before_the_visibility_column_reads_back_as_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v800.lbug");

        // The 8.0.0 Symbol table: no `visibility`.
        run(
            &path,
            &[
                "CREATE NODE TABLE Symbol(\
                    uid STRING, name STRING, kind STRING, repo_uid STRING, \
                    file_path STRING, start_line INT64, end_line INT64, \
                    signature STRING, summary STRING, content_hash STRING, \
                    pagerank_score DOUBLE, is_entry_point STRING, \
                    entry_point_kind STRING, framework_hint STRING, \
                    canonical_id STRING, PRIMARY KEY(uid))"
                    .to_string(),
                "CREATE (:Symbol {uid: 'old', name: 'GraphStore', kind: 'Class'})".to_string(),
            ],
        );

        let store = GraphStore::open_read_only(&path).unwrap();
        let conn = store.conn().unwrap();
        let mut rows = conn
            .query("MATCH (s:Symbol) WHERE s.uid = 'old' RETURN s.name, s.visibility")
            .expect("a query naming the migrated column must bind");
        let row = rows.next().expect("the pre-existing symbol must survive");
        assert_eq!(crate::read::extract_string(&row, 0).unwrap(), "GraphStore");
        assert_eq!(
            crate::read::extract_string(&row, 1).unwrap(),
            "",
            "a row written before the column existed reads back as the declared default"
        );
    }

    /// Every migration must name a table `init_schema` actually creates.
    ///
    /// This is the check the `Note.frontmatter_raw` ordering bug needed and did
    /// not have: a migration against a table that does not exist can only ever
    /// fail, and with the result discarded it failed invisibly.
    #[test]
    fn every_migration_names_a_table_the_schema_creates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.lbug");
        drop(GraphStore::create(&path).unwrap());

        for migration in COLUMN_MIGRATIONS {
            let columns = columns(&path, migration.table);
            assert!(
                !columns.is_empty(),
                "migration {}.{} names a table `init_schema` never creates",
                migration.table,
                migration.column
            );
            assert!(
                columns.contains(&migration.column.to_string()),
                "{}.{} is migrated but absent from the CREATE TABLE, so a fresh \
                 database would never get it",
                migration.table,
                migration.column
            );
        }
    }

    /// A fresh database reports nothing to migrate. Without this the read-only
    /// probe could be vacuous in the opposite direction — always "stale", so
    /// every read open would take the writer lock.
    #[test]
    fn a_current_database_needs_no_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.lbug");
        let store = GraphStore::create(&path).unwrap();
        let conn = store.conn().unwrap();
        assert!(
            GraphStore::missing_migration_columns(&conn).is_empty(),
            "a database created by this release must need no column migration"
        );
        // And re-applying them all is benign, which is what every normal open
        // does. The pre-fix code could not have told you either way.
        GraphStore::apply_column_migrations(&conn).unwrap();
    }

    /// Only "already there" is benign. The old `let _ =` swallowed everything,
    /// including "Table Note does not exist" and every read-only refusal.
    #[test]
    fn only_an_already_present_column_is_treated_as_benign() {
        assert!(is_column_already_present(
            "Runtime exception: Symbol table already has property visibility."
        ));
        assert!(!is_column_already_present(
            "Binder exception: Table Note does not exist."
        ));
        assert!(!is_column_already_present(
            "Connection exception: Cannot execute write operations in a read-only database!"
        ));
    }
}

/// nw-258(b): the loader every query route uses must honour the sidecar
/// version, not merely claim to.
#[cfg(test)]
mod git_activity_loader_tests {
    use super::GraphStore;
    use crate::git_activity_sidecar::GITACTIVITY_VERSION;

    /// The comment on this loader said "Version-checked"; the guard
    /// `a_newer_version_is_discarded_rather_than_misread` pinned that property
    /// on the OTHER loader — the one no query route uses. A future v3 would
    /// have been read as v2 by all three query paths and silently mis-ranked.
    #[test]
    fn the_ranking_loader_discards_a_sidecar_from_a_future_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.gitactivity.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "version": GITACTIVITY_VERSION + 1,
                "repos": { "repo:x": { "src/main.rs": 0.9 } }
            })
            .to_string(),
        )
        .unwrap();

        let store = GraphStore::in_memory().unwrap();
        store.load_git_activity_sidecar(&path).unwrap();

        assert!(
            !store.has_git_activity(),
            "a sidecar this build cannot interpret must be neutral, not read as \
             if it were the current version — which is what the loader's own \
             comment and the engine-side test both promise"
        );
        assert_eq!(store.git_activity_score("repo:x", "src/main.rs"), None);
    }

    /// The other direction, which keeps the first from over-correcting: the
    /// CURRENT version must still load. A version check that discards
    /// everything is indistinguishable from a loader that never worked.
    #[test]
    fn the_ranking_loader_still_loads_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.gitactivity.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "version": GITACTIVITY_VERSION,
                "repos": { "repo:x": { "src/main.rs": 0.9 } }
            })
            .to_string(),
        )
        .unwrap();

        let store = GraphStore::in_memory().unwrap();
        store.load_git_activity_sidecar(&path).unwrap();

        assert!(store.has_git_activity());
        assert_eq!(store.git_activity_score("repo:x", "src/main.rs"), Some(0.9));
    }

    /// nw-258(a)'s store-side half: the invalidator existed with ZERO callers,
    /// so nothing could ever have proved it works. Clearing must restore
    /// neutral ranking, and a reload after it must be visible — that pair is
    /// what the daemon's refresh depends on.
    #[test]
    fn clearing_the_cache_restores_neutral_ranking_and_a_reload_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.gitactivity.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "version": GITACTIVITY_VERSION,
                "repos": { "repo:x": { "src/main.rs": 0.9 } }
            })
            .to_string(),
        )
        .unwrap();

        let store = GraphStore::in_memory().unwrap();
        store.load_git_activity_sidecar(&path).unwrap();
        assert!(store.has_git_activity());

        store.clear_git_activity_cache();
        assert!(!store.has_git_activity());
        assert_eq!(store.git_activity_score("repo:x", "src/main.rs"), None);

        store.load_git_activity_sidecar(&path).unwrap();
        assert_eq!(store.git_activity_score("repo:x", "src/main.rs"), Some(0.9));
    }
}

/// nw-404: the writer-liveness veto on an unreadable-WAL verdict, exercised
/// through the OPEN FUNNEL rather than through the classifier alone.
#[cfg(test)]
mod live_writer_wal_tests {
    use super::GraphStore;

    /// nw-404. The veto belongs to the READ-ONLY open and to nothing else.
    ///
    /// The read-only leg is the defect: `impact --repo` / `brain context
    /// --no-tests` bypass the daemon, open read-only, meet the daemon's
    /// half-written WAL tail and get told the database is corrupt — with a
    /// runbook that moves aside the `.wal` the daemon is still appending to.
    ///
    /// The read-write leg is the COUNTERWEIGHT, and it is not hypothetical: the
    /// daemon holds this very lease for its whole life and then opens the store,
    /// so a blind probe would answer "a live writer holds it" to the writer
    /// itself and swallow the corruption diagnosis on the one path that most
    /// needs it. Both legs are asserted here against a lease this test actually
    /// holds, so neither can be broken without the other failing.
    #[cfg(unix)]
    #[test]
    fn only_a_read_only_open_lets_a_live_writer_retract_an_unreadable_wal_verdict() {
        use std::os::unix::io::AsRawFd;

        const ENGINE: &str = "Corrupted wal file. Read out invalid WAL record type.";
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.lbug");
        std::fs::write(&db, b"").unwrap();

        let lease = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(format!("{}.write.lock", db.display()))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "the test must actually hold the lease or it proves nothing"
        );

        assert_eq!(
            super::open_failure(&db, ENGINE.to_string(), false).corruption_kind(),
            None,
            "a read-only open meeting a live writer must not report corruption, \
             because its remedy moves aside a WAL that is still being written"
        );
        assert_eq!(
            super::open_failure(&db, ENGINE.to_string(), true).corruption_kind(),
            Some(crate::error::CorruptionKind::WalUnreadable),
            "a read-write open holds the lease itself, so the same probe would \
             be the writer asking about itself — it must keep the corruption \
             verdict and its recovery runbook"
        );
    }

    /// nw-404, review defect 1, AT THE OPEN FUNNEL — the frame that decides
    /// whether the operator sees `db_wal_corrupt`.
    ///
    /// `open_failure`'s `read_write` gate cannot cover this case, which is why
    /// its docblock no longer calls itself exact: `brain reindex-search` takes
    /// the write lease and then opens READ-ONLY, so it arrives here with
    /// `read_write: false` while holding the very lease the probe is about to
    /// find. Without the latch it is told to wait for a process that does not
    /// exist, and a genuinely damaged log goes unreported.
    ///
    /// The counterweight is the same open, same lease, latch dropped: that is
    /// the daemon-holds-it case nw-404 was filed for, and it must still retract
    /// the verdict.
    #[cfg(unix)]
    #[test]
    fn a_read_only_open_by_the_lease_holder_itself_still_reports_a_corrupt_wal() {
        use std::os::unix::io::AsRawFd;

        const ENGINE: &str = "Corrupted wal file. Read out invalid WAL record type.";
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.lbug");
        std::fs::write(&db, b"").unwrap();

        let lease = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(format!("{}.write.lock", db.display()))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "the test must actually hold the lease or it proves nothing"
        );

        let latch = crate::error::note_self_held_write_lease(&db);
        assert_eq!(
            super::open_failure(&db, ENGINE.to_string(), false).corruption_kind(),
            Some(crate::error::CorruptionKind::WalUnreadable),
            "the process that holds the lease is not 'another process' — it must \
             see the damage and get the runbook, even opening read-only"
        );

        drop(latch);
        assert_eq!(
            super::open_failure(&db, ENGINE.to_string(), false).corruption_kind(),
            None,
            "and with the lease held by someone this process did not record, the \
             read-only open must still report contention rather than damage"
        );
    }

    /// The narrowness half of nw-404, at the surface a user actually touches.
    ///
    /// A 0-byte `<db>.wal` opens and serves today — an empty log is a log with
    /// nothing in it, not a damaged one — and the veto must not change that in
    /// either direction: not by declining the open, and not by routing a
    /// perfectly ordinary open through the contention arm. The veto only ever
    /// runs on the ERROR branch of `open_lbug_with_recovery`, and this is what
    /// pins that.
    #[test]
    fn a_zero_byte_write_ahead_log_still_opens_and_serves() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.lbug");
        {
            let store = GraphStore::open_or_create(&db).unwrap();
            store.ensure_data_instance_id("2051a9da").unwrap();
        }
        std::fs::write(format!("{}.wal", db.display()), b"").unwrap();

        let reopened = GraphStore::open_read_only(&db)
            .expect("a 0-byte write-ahead log is an empty log, not a corrupt one");
        assert_eq!(
            reopened.data_instance_id().unwrap().as_deref(),
            Some("2051a9da"),
            "and it must still SERVE, not merely open"
        );
    }
}

#[cfg(test)]
mod hardening_activity_tests {
    use super::*;
    #[test]
    fn removed_repo_scores_stay_neutral_while_other_repo_survives() {
        let store = GraphStore::in_memory().unwrap();
        store.load_git_activity_cache(HashMap::from([
            ("removed".into(), HashMap::from([("same.rs".into(), 0.9)])),
            ("retained".into(), HashMap::from([("same.rs".into(), 0.2)])),
        ]));
        store.clear_repo_git_activity("removed");
        assert_eq!(store.git_activity_score("removed", "same.rs"), None);
        assert_eq!(store.git_activity_score("retained", "same.rs"), Some(0.2));
        store.load_git_activity_cache(HashMap::from([
            ("removed".into(), HashMap::from([("same.rs".into(), 0.1)])),
            ("retained".into(), HashMap::from([("same.rs".into(), 0.2)])),
        ]));
        assert_eq!(store.git_activity_score("removed", "same.rs"), Some(0.1));
    }
}

#[cfg(test)]
pub(crate) mod engine_format_open_tests {
    use super::{GraphStore, PublicationIdentity, acquire_db_write_lease, bounded_system_config};
    use crate::StoreError;
    use crate::engine_format::{ENGINE_FORMAT_META_KEY, ENGINE_FORMAT_VALUE, sidecar_path};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    /// Every regular file under `dir`, with its bytes.
    pub(crate) fn tree_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    fn repo(uid: &str) -> nestweaver_schema::Repo {
        nestweaver_schema::Repo {
            uid: uid.to_string(),
            url: format!("file:///{uid}"),
            indexed_sha: "sha".to_string(),
            staleness_commits_behind: 0,
            instance_id: "default".to_string(),
            name: None,
            root_path: None,
        }
    }

    /// A database in the shape every release before the LadybugDB 0.21 cutover
    /// left behind: a complete NestWeaver schema and identity, NO engine-format
    /// `Meta` row and NO sidecar. Built by creating a current database and then
    /// removing both markers, because this build cannot run the old engine.
    /// The pre-open check never reads anything the old engine would have
    /// written differently, so the shape is what matters.
    pub(crate) fn make_legacy_fixture(path: &Path) {
        {
            let store = GraphStore::create(path).unwrap();
            store.insert_repo(&repo("repo:café")).unwrap();
        }
        {
            let db = lbug::Database::new(path, bounded_system_config()).unwrap();
            let conn = crate::db::StoreConnection::unguarded(lbug::Connection::new(&db).unwrap());
            conn.query(&format!(
                "MATCH (m:Meta) WHERE m.key = '{ENGINE_FORMAT_META_KEY}' DELETE m"
            ))
            .unwrap();
            conn.query("CHECKPOINT").unwrap();
        }
        std::fs::remove_file(sidecar_path(path)).unwrap();
        for suffix in [".wal", ".wal.checkpoint", ".shadow"] {
            let debris = PathBuf::from(format!("{}{suffix}", path.display()));
            assert!(!debris.exists(), "fixture left {}", debris.display());
        }
    }

    fn marker_in(path: &Path) -> Option<String> {
        let db = lbug::Database::new(path, bounded_system_config().read_only(true)).unwrap();
        let conn = crate::db::StoreConnection::unguarded(lbug::Connection::new(&db).unwrap());
        GraphStore::meta_value_by_scan(&conn, ENGINE_FORMAT_META_KEY).unwrap()
    }

    fn assert_rebuild_required(result: Result<GraphStore, StoreError>, what: &str) {
        match result {
            Err(StoreError::RebuildRequired { path, reason }) => {
                assert!(path.ends_with("graph.lbug"), "{what}: {}", path.display());
                assert!(!reason.is_empty(), "{what}");
            }
            Err(other) => panic!("{what}: expected RebuildRequired, got {other}"),
            Ok(_) => panic!("{what}: a pre-cutover database was opened"),
        }
    }

    /// Unpack one of the databases LadybugDB 0.20.4 wrote
    /// (`testdata/lbug-0.20.4/`, built by the generator beside them).
    ///
    /// `NESTWEAVER_OLD_ENGINE_FIXTURE_DIR`, when set, points at freshly
    /// generated UNCOMPRESSED files instead: `regenerate.sh` uses it to check a
    /// new fixture with this engine before replacing the committed one.
    pub(crate) fn old_engine_fixture(dir: &Path, name: &str) -> PathBuf {
        let target = dir.join(name);
        if let Some(fresh) = std::env::var_os("NESTWEAVER_OLD_ENGINE_FIXTURE_DIR") {
            for suffix in ["", ".wal"] {
                let source = Path::new(&fresh).join(format!("{name}{suffix}"));
                if source.exists() {
                    std::fs::copy(&source, format!("{}{suffix}", target.display())).unwrap();
                }
            }
            return target;
        }
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/lbug-0.20.4");
        for suffix in ["", ".wal"] {
            let packed = source.join(format!("{name}{suffix}.zst"));
            if !packed.exists() {
                continue;
            }
            let mut decoder =
                crate::zstd::Decoder::new(std::fs::File::open(&packed).unwrap()).unwrap();
            let mut out =
                std::fs::File::create(PathBuf::from(format!("{}{suffix}", target.display())))
                    .unwrap();
            std::io::copy(&mut decoder, &mut out).unwrap();
        }
        target
    }

    /// A create that fails withdraws its engine-format claim, so no sidecar is
    /// left to vouch for a file that appears at the path later.
    #[cfg(unix)]
    #[test]
    fn a_failed_create_leaves_no_engine_format_claim() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"").unwrap();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000)).unwrap();
        let created = GraphStore::create(&db);
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            created.is_err(),
            "the engine cannot open an unreadable file"
        );
        assert!(
            !sidecar_path(&db).exists(),
            "a failed create must withdraw its claim"
        );
    }

    /// A stray sidecar (left by a deleted database) must never make this
    /// engine adopt an old-engine database that later appears at the path:
    /// the database itself carries no marker, so the two disagree and the
    /// open is refused, with no byte changed and no marker written.
    #[test]
    fn a_stray_sidecar_cannot_adopt_an_old_engine_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = old_engine_fixture(dir.path(), "pre-cutover.lbug");
        crate::engine_format::write_sidecar(&db).unwrap();
        let before = tree_bytes(dir.path());
        for open in [
            GraphStore::open(&db),
            GraphStore::open_read_only(&db),
            GraphStore::open_or_create(&db),
        ] {
            match open {
                Err(StoreError::RebuildRequired { reason, .. }) => {
                    assert!(reason.contains("disagree"), "{reason}")
                }
                Err(other) => panic!("expected a rebuild refusal, got {other}"),
                Ok(_) => panic!("a stray sidecar adopted an old-engine database"),
            }
        }
        assert_eq!(tree_bytes(dir.path()), before);
        assert_eq!(
            marker_in(&db),
            None,
            "no engine-format marker may be written into it"
        );
    }

    fn meta_rows(path: &Path) -> Vec<(String, String)> {
        let db = lbug::Database::new(path, bounded_system_config().read_only(true)).unwrap();
        let conn = lbug::Connection::new(&db).unwrap();
        let mut rows: Vec<(String, String)> = conn
            .query("MATCH (m:Meta) RETURN m.key, m.value")
            .unwrap()
            .map(|row| {
                let row = row.unwrap();
                (
                    crate::read::extract_string(&row, 0).unwrap(),
                    crate::read::extract_string(&row, 1).unwrap(),
                )
            })
            .collect();
        rows.sort();
        rows
    }

    /// A foreign graph in a publication slot, with a leftover log that only a
    /// writable open can recover, is refused by the identity-checked open
    /// BEFORE anything NestWeaver writes: its identity is not replaced, no
    /// identity is minted, no migration runs. Absent or unparsable identities
    /// and a missing file fail closed.
    #[test]
    fn the_identity_checked_open_refuses_a_foreign_graph_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let expected = PublicationIdentity::new_brain();

        let foreign = dir.path().join("foreign.lbug");
        drop(GraphStore::create(&foreign).unwrap());
        let before = meta_rows(&foreign);
        std::fs::write(format!("{}.wal.checkpoint", foreign.display()), b"").unwrap();
        let authority = acquire_db_write_lease(&foreign).unwrap();
        let error =
            GraphStore::open_expecting_identity_with_authority(&foreign, &authority, &expected)
                .err()
                .expect("a foreign graph must be refused");
        assert!(
            error
                .to_string()
                .contains("is not the selected publication"),
            "{error}"
        );
        drop(authority);
        assert_eq!(
            meta_rows(&foreign),
            before,
            "its identity must be untouched"
        );

        // No identity at all: refused, and none is minted.
        let bare = dir.path().join("bare.lbug");
        {
            let db = lbug::Database::new(&bare, bounded_system_config()).unwrap();
            super::stamp_engine_format_marker(&db).unwrap();
        }
        crate::engine_format::write_sidecar(&bare).unwrap();
        let authority = acquire_db_write_lease(&bare).unwrap();
        assert!(
            GraphStore::open_expecting_identity_with_authority(&bare, &authority, &expected)
                .is_err()
        );
        drop(authority);
        assert!(
            meta_rows(&bare)
                .iter()
                .all(|(key, _)| !key.starts_with("publication.")),
            "no identity may be minted: {:?}",
            meta_rows(&bare)
        );

        // A missing file is refused, never created.
        let missing = dir.path().join("missing.lbug");
        let authority = acquire_db_write_lease(&missing).unwrap();
        let _ = std::fs::remove_file(&missing);
        assert!(
            GraphStore::open_expecting_identity_with_authority(&missing, &authority, &expected)
                .is_err()
        );
        drop(authority);

        // Counterweight: the graph CURRENT names opens.
        let right = dir.path().join("right.lbug");
        drop(GraphStore::create_with_publication_identity(&right, &expected).unwrap());
        let authority = acquire_db_write_lease(&right).unwrap();
        GraphStore::open_expecting_identity_with_authority(&right, &authority, &expected)
            .expect("the selected graph opens");
    }

    /// A sidecar written for a DIFFERENT file, beside an old-engine database
    /// that has a log: counted as no sidecar, so the file is refused before
    /// any open, and neither it nor its log changes by a byte.
    #[test]
    fn a_stray_sidecar_with_crash_debris_is_refused_before_any_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = old_engine_fixture(dir.path(), "pre-cutover-wal.lbug");
        let elsewhere = dir.path().join("elsewhere.lbug");
        std::fs::write(&elsewhere, b"another file").unwrap();
        crate::engine_format::write_sidecar(&elsewhere).unwrap();
        std::fs::rename(sidecar_path(&elsewhere), sidecar_path(&db)).unwrap();
        std::fs::remove_file(&elsewhere).unwrap();
        let before = tree_bytes(dir.path());
        for open in [GraphStore::open(&db), GraphStore::open_or_create(&db)] {
            match open {
                Err(StoreError::RebuildRequired { reason, .. }) => {
                    assert!(reason.contains("crash debris"), "{reason}")
                }
                Err(other) => panic!("expected the pre-open refusal, got {other}"),
                Ok(_) => panic!("a stray sidecar let an old-engine log be replayed"),
            }
        }
        assert_eq!(
            tree_bytes(dir.path()),
            before,
            "nothing opened, nothing written"
        );
    }

    /// Counterweight: this engine's own database, crashed IN PLACE with a
    /// log beside it, still recovers: the sidecar names this very file.
    #[test]
    fn a_new_database_with_crash_debris_in_place_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        drop(GraphStore::create(&db).unwrap());
        assert!(
            std::fs::read_to_string(sidecar_path(&db))
                .unwrap()
                .contains("file="),
            "a create binds its claim to the file"
        );
        std::fs::write(dir.path().join("graph.lbug.wal.checkpoint"), b"").unwrap();
        drop(GraphStore::open(&db).expect("its own crash debris must not block recovery"));
    }

    /// LadybugDB 0.22 detects the legacy non-ASCII hash slot and refuses a
    /// primary-key lookup instead of silently missing it. Scans still read
    /// the row, so NestWeaver's read-only rebuild exemption remains usable.
    #[test]
    fn a_pk_lookup_rejects_a_non_ascii_key_the_old_engine_wrote_but_a_scan_finds_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = old_engine_fixture(dir.path(), "pre-cutover.lbug");
        let raw = lbug::Database::new(&db, bounded_system_config().read_only(true)).unwrap();
        let conn = lbug::Connection::new(&raw).unwrap();
        let count = |query: &str| conn.query(query).unwrap().count();
        let error = conn
            .query("MATCH (r:Repo {uid: 'repo:default:café'}) RETURN r.uid")
            .expect_err("legacy non-ASCII primary-key lookup must fail loudly")
            .to_string();
        assert!(
            error.contains("stale string primary-key hash index"),
            "{error}"
        );
        let scanned: Vec<String> = conn
            .query("MATCH (r:Repo) RETURN r.uid")
            .unwrap()
            .map(|row| crate::read::extract_string(&row.unwrap(), 0).unwrap())
            .collect();
        assert!(
            scanned.iter().any(|uid| uid == "repo:default:café"),
            "{scanned:?}"
        );
        assert_eq!(
            count("MATCH (m:Meta {key: 'publication.brain_uuid'}) RETURN m.value"),
            1,
            "an ASCII key hashes the same under both engines"
        );
    }

    /// The same file through NestWeaver: refused on every constructor with no
    /// byte changed, and the legacy exemption reads its identity and its
    /// non-ASCII repository by scan.
    #[test]
    fn a_database_the_old_engine_wrote_is_refused_and_read_only_by_scan() {
        let dir = tempfile::tempdir().unwrap();
        let db = old_engine_fixture(dir.path(), "pre-cutover.lbug");
        let before = tree_bytes(dir.path());
        for open in [
            GraphStore::open(&db),
            GraphStore::open_read_only(&db),
            GraphStore::open_read_only_without_migration(&db),
        ] {
            assert!(
                matches!(open, Err(StoreError::RebuildRequired { .. })),
                "{:?}",
                open.err()
            );
        }
        assert_eq!(tree_bytes(dir.path()), before);
        let store = GraphStore::open_read_only_allowing_legacy_engine(&db).unwrap();
        assert!(store.is_legacy_engine());
        assert_eq!(
            store.publication_identity().unwrap().unwrap().brain_uuid,
            "3f2b8c1e-5d4a-4e6f-9a7b-1c2d3e4f5a6b"
        );
        assert_eq!(
            store.data_instance_id().unwrap().as_deref(),
            Some("default")
        );
        let repos = store.list_repos(None).unwrap();
        assert_eq!(repos.len(), 1, "{repos:?}");
        assert_eq!(repos[0].uid, "repo:default:café");
        drop(store);
        assert_eq!(
            tree_bytes(dir.path()),
            before,
            "the exemption writes nothing"
        );
    }

    /// An old-engine file with its last write still in the log is refused
    /// BEFORE any engine replays it, and the exemption names the way out.
    #[test]
    fn an_old_engine_log_is_refused_before_replay() {
        let dir = tempfile::tempdir().unwrap();
        let db = old_engine_fixture(dir.path(), "pre-cutover-wal.lbug");
        assert!(dir.path().join("pre-cutover-wal.lbug.wal").exists());
        let before = tree_bytes(dir.path());
        let refused = GraphStore::open(&db).err().expect("refused");
        assert!(refused.is_rebuild_required(), "{refused}");
        assert!(refused.to_string().contains(".wal"), "{refused}");
        let exempt = GraphStore::open_legacy_engine_read_only(&db)
            .err()
            .expect("the exemption must not replay an old-engine log");
        assert!(
            exempt.to_string().contains("previous NestWeaver version"),
            "{exempt}"
        );
        assert_eq!(
            tree_bytes(dir.path()),
            before,
            "nothing replayed, nothing written"
        );
    }

    #[test]
    fn a_fresh_database_carries_both_markers_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        drop(GraphStore::create(&db).unwrap());
        assert_eq!(
            std::fs::read_to_string(sidecar_path(&db))
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .trim(),
            ENGINE_FORMAT_VALUE
        );
        assert_eq!(marker_in(&db).as_deref(), Some(ENGINE_FORMAT_VALUE));
        drop(GraphStore::open(&db).unwrap());
        drop(GraphStore::open_read_only(&db).unwrap());
    }

    /// The owner's decision: refused on EVERY constructor, with the typed
    /// error, and the refusal changes no byte on disk (the engine never opened
    /// the file writable, so nothing replayed or checkpointed).
    #[test]
    fn a_database_without_the_marker_is_refused_on_every_open_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        make_legacy_fixture(&db);
        let before = tree_bytes(dir.path());

        assert_rebuild_required(GraphStore::open(&db), "open");
        assert_rebuild_required(GraphStore::create(&db), "create over it");
        assert_rebuild_required(GraphStore::open_or_create(&db), "open_or_create");
        assert_rebuild_required(GraphStore::open_read_only(&db), "open_read_only");
        assert_rebuild_required(
            GraphStore::open_read_only_without_migration(&db),
            "open_read_only_without_migration",
        );
        assert!(
            GraphStore::check_engine_format(&db)
                .unwrap_err()
                .is_rebuild_required()
        );

        assert_eq!(
            tree_bytes(dir.path()),
            before,
            "a refused open changed the database directory"
        );
    }

    #[test]
    fn a_lost_sidecar_is_rederived_from_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        drop(GraphStore::create(&db).unwrap());
        std::fs::remove_file(sidecar_path(&db)).unwrap();

        drop(GraphStore::open_read_only(&db).unwrap());
        assert!(
            !sidecar_path(&db).exists(),
            "a read-only open verifies but never adds a file"
        );
        drop(GraphStore::open(&db).unwrap());
        assert_eq!(
            std::fs::read_to_string(sidecar_path(&db))
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .trim(),
            ENGINE_FORMAT_VALUE,
            "a writable open rewrites the sidecar it verified"
        );
    }

    /// A current database whose writer died before a checkpoint: the image is
    /// the data file plus a live `.wal`, captured while the store is open.
    fn crashed_image(sidecar: bool) -> (tempfile::TempDir, PathBuf) {
        let live = tempfile::tempdir().unwrap();
        let live_db = live.path().join("graph.lbug");
        let crashed = tempfile::tempdir().unwrap();
        let crashed_db = crashed.path().join("graph.lbug");
        let store = GraphStore::create(&live_db).unwrap();
        store.insert_repo(&repo("repo:after-crash")).unwrap();
        let wal = PathBuf::from(format!("{}.wal", live_db.display()));
        assert!(wal.exists(), "the write must still be in the log");
        std::fs::copy(&live_db, &crashed_db).unwrap();
        std::fs::copy(&wal, format!("{}.wal", crashed_db.display())).unwrap();
        if sidecar {
            std::fs::copy(sidecar_path(&live_db), sidecar_path(&crashed_db)).unwrap();
            // A copy path re-binds the claim to the copy, as a restore does.
            crate::engine_format::restamp_after_copy(&crashed_db).unwrap();
        }
        drop(store);
        (crashed, crashed_db)
    }

    #[test]
    fn a_fresh_database_that_crashed_mid_write_still_recovers() {
        let (_dir, db) = crashed_image(true);
        let store = GraphStore::open(&db).unwrap();
        let repos = store.list_repos(None).unwrap();
        assert!(
            repos.iter().any(|repo| repo.uid == "repo:after-crash"),
            "the committed write in the log must be replayed: {repos:?}"
        );
    }

    /// Conservative by design: without the sidecar, a log beside the file
    /// means even a read-only probe would replay records of an unknown format.
    #[test]
    fn a_crashed_database_that_also_lost_its_sidecar_is_refused_untouched() {
        let (dir, db) = crashed_image(false);
        let before = tree_bytes(dir.path());
        let error = GraphStore::open(&db).err().expect("must refuse");
        assert!(error.is_rebuild_required(), "{error}");
        assert!(error.to_string().contains(".wal"), "{error}");
        assert_eq!(tree_bytes(dir.path()), before);
    }

    #[test]
    fn the_legacy_exemption_reads_identity_by_scan_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        make_legacy_fixture(&db);
        let before = tree_bytes(dir.path());

        let store = GraphStore::open_read_only_allowing_legacy_engine(&db).unwrap();
        assert!(store.is_legacy_engine());
        assert!(!store.is_read_write());
        assert!(store.publication_identity().unwrap().is_some());
        let repos = store.list_repos(None).unwrap();
        assert_eq!(repos.len(), 1, "{repos:?}");
        drop(store);

        assert_eq!(tree_bytes(dir.path()), before);
        assert!(
            !sidecar_path(&db).exists(),
            "the exemption must never stamp"
        );
    }

    #[test]
    fn the_refusal_names_the_code_and_the_rebuild_in_its_own_text() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        make_legacy_fixture(&db);
        let text = GraphStore::open(&db).err().unwrap().to_string();
        assert!(text.contains(crate::DB_REBUILD_REQUIRED_CODE), "{text}");
        assert!(text.contains("nestweaver publication rebuild"), "{text}");
        assert!(text.contains(&db.display().to_string()), "{text}");
    }
}

/// The crash-recovery arms re-derived against LadybugDB 0.21's recovery
/// (`src/storage/wal/wal_replayer.cpp`, `src/storage/checkpointer.cpp`,
/// `src/storage/wal/wal.cpp`).
#[cfg(test)]
mod wal_recovery_arm_tests {
    use super::*;
    use crate::error::{CheckpointFailure, classify_checkpoint_failure};

    fn stale_files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(prefix)
            })
            .collect()
    }

    /// A committed-but-uncheckpointed log from ANOTHER database, dropped in as
    /// this database's frozen log: exactly the ID mismatch the stale arm keys
    /// on. The arm must recover the open AND keep every byte of the log.
    #[test]
    fn a_foreign_frozen_log_is_renamed_aside_and_the_open_recovers() {
        let other = tempfile::tempdir().unwrap();
        let other_db = other.path().join("other.lbug");
        let other_store = GraphStore::create(&other_db).unwrap();
        other_store
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:other".to_string(),
                url: "file:///other".to_string(),
                indexed_sha: "x".to_string(),
                staleness_commits_behind: 0,
                instance_id: "default".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        let foreign_log = std::fs::read(format!("{}.wal", other_db.display())).unwrap();
        drop(other_store);

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let target_store = GraphStore::create(&db).unwrap();
        target_store
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:target".to_string(),
                url: "file:///target".to_string(),
                indexed_sha: "target-sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "default".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        drop(target_store);
        std::fs::write(format!("{}.wal.checkpoint", db.display()), &foreign_log).unwrap();

        let authority = acquire_db_write_lease(&db).unwrap();
        let store = GraphStore::open_with_authority(&db, &authority)
            .expect("the stale-checkpoint arm must recover the open");
        let repos = store.list_repos(None).unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].uid, "repo:target");
        assert_eq!(repos[0].url, "file:///target");
        assert_eq!(repos[0].indexed_sha, "target-sha");
        assert_eq!(repos[0].staleness_commits_behind, 0);
        assert_eq!(repos[0].instance_id, "default");
        assert_eq!(repos[0].name, None);
        assert_eq!(repos[0].root_path, None);
        drop(store);

        assert!(!dir.path().join("brain.lbug.wal.checkpoint").exists());
        let aside = stale_files(dir.path(), "brain.lbug.wal.checkpoint.stale-");
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(
            std::fs::read(&aside[0]).unwrap(),
            foreign_log,
            "renamed, never deleted: every byte of the log survives"
        );
    }

    /// A `.shadow` the filesystem cannot describe (here a symlink loop) is
    /// possibly live. Both arms used to read it as absent or empty
    /// (`exists()` is false on error, `unwrap_or(true)` called it empty).
    #[cfg(unix)]
    #[test]
    fn both_arms_decline_when_the_shadow_cannot_be_inspected() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"db").unwrap();
        std::os::unix::fs::symlink("brain.lbug.shadow", dir.path().join("brain.lbug.shadow"))
            .unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"frozen").unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();
        assert!(quarantine_stale_checkpoint(&db, Some(&authority)).is_none());
        assert!(dir.path().join("brain.lbug.wal.checkpoint").exists());

        std::fs::remove_file(dir.path().join("brain.lbug.wal.checkpoint")).unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal"), b"live").unwrap();
        assert!(quarantine_orphaned_wal(&db, Some(&authority)).is_none());
        assert_eq!(
            std::fs::read(dir.path().join("brain.lbug.wal")).unwrap(),
            b"live"
        );
    }

    /// The engine's exact text for the missing shadow: `LocalFileSystem::openFile`
    /// throws `IOException(std::format("Cannot open file {}: {}", fullPath,
    /// posixErrMessage()))` (`src/common/file_system/local_file_system.cpp`),
    /// and `IOException` prefixes "IO exception: "
    /// (`src/include/common/exception/io.h`). The path is the real one at
    /// test time, so the detector sees what the engine would print.
    fn shadow_missing(db: &Path) -> String {
        format!(
            "IO exception: Cannot open file {}.shadow: No such file or directory",
            db.display()
        )
    }

    /// The engine's exact text for the zero-length shadow:
    /// `FileDBIDUtils::verifyDatabaseID` (`src/storage/file_db_id_utils.cpp`)
    /// wrapped by `RuntimeException`'s "Runtime exception: " prefix
    /// (`src/include/common/exception/runtime.h`).
    fn shadow_id_mismatch(db: &Path) -> String {
        format!(
            "Runtime exception: Database ID for temporary file '{}.shadow' does not match \
             the current database. This file may have been left behind from a previous \
             database with the same name. If it is safe to do so, please delete this file \
             and restart the database.",
            db.display()
        )
    }

    /// A frozen log ending in CHECKPOINT whose pages were applied before the
    /// crash: named precisely, with the ONE move that fixes it, and nothing is
    /// moved automatically.
    #[test]
    fn a_frozen_log_whose_pages_were_applied_gets_a_targeted_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(&db, b"db").unwrap();
        let frozen = dir.path().join("brain.lbug.wal.checkpoint");
        std::fs::write(&frozen, b"frozen-ending-in-checkpoint").unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal"), b"later-commits").unwrap();

        assert_eq!(
            frozen_checkpoint_already_applied(&db, &shadow_missing(&db)),
            Some(frozen.clone())
        );
        assert!(frozen.exists(), "a diagnostic, not an automatic move");
        assert!(dir.path().join("brain.lbug.wal").exists());

        let error = StoreError::FrozenCheckpointAlreadyApplied(Box::new(
            crate::error::FrozenCheckpointApplied {
                path: db.clone(),
                frozen: frozen.clone(),
                detail: shadow_missing(&db),
            },
        ));
        let text = error.to_string();
        assert!(
            text.contains(&format!(
                "mv {} {}.applied",
                frozen.display(),
                frozen.display()
            )),
            "{text}"
        );
        assert!(text.contains("Do NOT move"), "{text}");
        assert!(text.contains("KEEP the .applied file"), "{text}");
        assert!(
            crate::error::classify_engine_corruption(&text).is_none(),
            "not corruption: {text}"
        );

        // The zero-length shadow a crash between truncate and unlink leaves.
        let shadow = dir.path().join("brain.lbug.shadow");
        std::fs::write(&shadow, b"").unwrap();
        let id_mismatch = shadow_id_mismatch(&db);
        assert_eq!(
            frozen_checkpoint_already_applied(&db, &id_mismatch),
            Some(frozen.clone())
        );
        assert!(
            frozen_checkpoint_already_applied(&db, &shadow_missing(&db)).is_none(),
            "a present shadow is not the missing-shadow message"
        );
        std::fs::write(&shadow, b"not-empty").unwrap();
        assert!(
            frozen_checkpoint_already_applied(&db, &id_mismatch).is_none(),
            "a non-empty shadow may hold unapplied pages"
        );
        std::fs::remove_file(&shadow).unwrap();

        // Counterweights: any other shape is not this state.
        std::fs::write(dir.path().join("brain.lbug.shadow"), b"s").unwrap();
        assert!(frozen_checkpoint_already_applied(&db, &shadow_missing(&db)).is_none());
        std::fs::remove_file(dir.path().join("brain.lbug.shadow")).unwrap();
        assert!(frozen_checkpoint_already_applied(&db, "database is locked").is_none());
        std::fs::remove_file(&frozen).unwrap();
        assert!(frozen_checkpoint_already_applied(&db, &shadow_missing(&db)).is_none());
    }

    fn format_49_fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/lbug-0.22.3")
            .join(name);
        std::fs::read(path).unwrap()
    }

    #[test]
    fn format_49_read_only_does_not_upgrade_or_create_a_rollback_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.lbug");
        let original =
            crate::zstd::decode_all(&format_49_fixture("upgrade-clean.lbug.zst")).unwrap();
        std::fs::write(&db, &original).unwrap();
        std::fs::write(
            db.with_added_extension("engine-format"),
            format_49_fixture("upgrade-clean.lbug.engine-format"),
        )
        .unwrap();
        let store = GraphStore::open_read_only_without_migration(&db).unwrap();
        assert!(store.count_symbols().unwrap() > 0);
        drop(store);
        assert_eq!(std::fs::read(&db).unwrap(), original);
        assert!(!db.with_added_extension("pre-format-55").exists());
    }

    #[test]
    fn format_49_torn_wal_is_refused_and_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.lbug");
        let graph = crate::zstd::decode_all(&format_49_fixture("upgrade-wal.lbug.zst")).unwrap();
        let wal = crate::zstd::decode_all(&format_49_fixture("upgrade-torn.lbug.wal.zst")).unwrap();
        std::fs::write(&db, graph).unwrap();
        std::fs::write(db.with_added_extension("wal"), &wal).unwrap();
        std::fs::write(
            db.with_added_extension("engine-format"),
            format_49_fixture("upgrade-wal.lbug.engine-format"),
        )
        .unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&db).unwrap();
        assert!(GraphStore::open_with_authority(&db, &lease).is_err());
        assert_eq!(std::fs::read(db.with_added_extension("wal")).unwrap(), wal);
    }

    #[test]
    fn format_49_wal_replays_and_retains_a_byte_identical_upgrade_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.lbug");
        let graph = crate::zstd::decode_all(&format_49_fixture("upgrade-wal.lbug.zst")).unwrap();
        let wal = crate::zstd::decode_all(&format_49_fixture("upgrade-wal.lbug.wal.zst")).unwrap();
        std::fs::write(&path, &graph).unwrap();
        std::fs::write(path.with_added_extension("wal"), &wal).unwrap();
        std::fs::write(
            path.with_added_extension("engine-format"),
            format_49_fixture("upgrade-wal.lbug.engine-format"),
        )
        .unwrap();
        let lease = crate::write_lease::acquire_existing_db_write_lease(&path).unwrap();
        let store = GraphStore::open_with_authority(&path, &lease).unwrap();
        let symbols = store.count_symbols().unwrap();
        assert!(symbols > 0, "fixture symbol rows remain readable");
        let copied = dir.path().join("upgrade.lbug.pre-format-55");
        assert_eq!(std::fs::read(copied.join("upgrade.lbug")).unwrap(), graph);
        assert_eq!(std::fs::read(copied.join("upgrade.lbug.wal")).unwrap(), wal);
        let conn = store.conn().unwrap();
        assert_eq!(
            conn.query("MATCH (r:Repo) WHERE r.uid = 'repo:default:wal-雪' RETURN r.uid")
                .unwrap()
                .count(),
            1
        );
        drop(conn);
        store.checkpoint().unwrap();
        drop(store);
        assert_eq!(
            crate::storage_upgrade::read_storage_version(&path, &lease).unwrap(),
            Some(crate::storage_upgrade::TARGET_FORMAT)
        );
    }

    #[test]
    fn automatic_checkpoint_failure_after_commit_returns_ok() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw.lbug");
        let db = lbug::Database::new(
            &path,
            bounded_system_config()
                .auto_checkpoint(true)
                .checkpoint_threshold(0),
        )
        .unwrap();
        let conn = lbug::Connection::new(&db).unwrap();
        conn.query("CREATE NODE TABLE T(k STRING, PRIMARY KEY(k))")
            .unwrap();
        let frozen = path.with_added_extension("wal.checkpoint");
        std::fs::write(&frozen, b"").unwrap();
        conn.query("CREATE (:T {k: 'kept'})").unwrap();
        assert_eq!(conn.query("MATCH (t:T) RETURN t.k").unwrap().count(), 1);
        assert!(frozen.exists());
        let error = conn
            .query("CHECKPOINT")
            .expect_err("explicit checkpoint must fail");
        assert_eq!(
            classify_checkpoint_failure(&error.to_string()),
            Some(CheckpointFailure::FrozenWalPending),
        );
    }

    #[test]
    fn a_poisoned_write_error_flags_a_reopen_and_reports_uncertain_outcome() {
        let store = GraphStore::in_memory().unwrap();
        let conn = store.conn().unwrap();
        for prefix in [
            "",
            "Transaction committed successfully, but the checkpoint it requires failed. ",
        ] {
            let message = format!(
                "{prefix}WAL is in a panic state and refuses further writes until restart. Original error: test disk error"
            );
            let error = conn
                .settle(Err(lbug::Error::FailedQuery(message)))
                .unwrap_err();
            let error = StoreError::from(error);
            assert!(!error.is_committed_despite_error(), "{error}");
            assert!(error.to_string().contains("outcome is unknown"), "{error}");
            assert_eq!(store.reopen_reason(), Some(ReopenReason::WalPoisoned));
            assert!(
                store
                    .wal_poison_error()
                    .unwrap()
                    .contains("test disk error")
            );
        }
        assert!(classify_checkpoint_failure("write-write conflict").is_none());
    }

    /// Real Linux I/O fault at the pinned engine's sync syscall. The shim is
    /// scoped to a disposable WAL in a child process, so other tests cannot
    /// consume the injected fault or inherit poisoned state.
    #[cfg(target_os = "linux")]
    #[test]
    fn commit_wal_sync_failure_is_reported_as_outcome_unknown() {
        const CHILD: &str = "NW_WAL_SYNC_FAULT_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = std::path::PathBuf::from(root);
            let path = root.join("db.lbug");
            let flag = root.join("fail");
            let fault_log = root.join("fault.log");
            let store = GraphStore::create(&path).unwrap();
            store
                .insert_symbol(&bulk_copy_symbol("acknowledged"))
                .unwrap();
            assert!(store.lookup_symbol("acknowledged").is_ok());
            std::fs::write(&flag, b"fail").unwrap();

            let error = store
                .insert_symbol(&bulk_copy_symbol("uncertain"))
                .unwrap_err();
            eprintln!("first failed commit: {error}");
            assert_eq!(
                error.checkpoint_failure(),
                Some(CheckpointFailure::WalPoisoned)
            );
            assert!(!error.is_committed_despite_error());
            assert!(error.to_string().contains("outcome is unknown"), "{error}");
            assert_eq!(store.reopen_reason(), Some(ReopenReason::WalPoisoned));
            assert!(
                std::fs::read_to_string(&fault_log)
                    .unwrap()
                    .contains("WAL sync EIO")
            );
            let old_read = store.lookup_symbol("acknowledged");
            eprintln!("old handle read available: {}", old_read.is_ok());
            let error = store
                .insert_symbol(&bulk_copy_symbol("refused"))
                .unwrap_err();
            assert!(!error.is_committed_despite_error(), "{error}");

            let conn = store.conn().unwrap();
            let started = std::time::Instant::now();
            assert_eq!(
                store
                    .reopen_after_deferred_checkpoint_waiting(
                        None,
                        std::time::Duration::from_millis(15)
                    )
                    .unwrap(),
                ReopenOutcome::Busy
            );
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            drop(conn);

            if flag.exists() {
                for _ in 0..2 {
                    let error = store.reopen_after_deferred_checkpoint(None).unwrap_err();
                    eprintln!("persistent reopen refusal: {error}");
                    assert!(store.reopen_required());
                    assert!(store.reopen_failure().is_some());
                    let error = store.lookup_symbol("acknowledged").unwrap_err();
                    assert!(
                        error.to_string().contains("closed while it reopens"),
                        "{error}"
                    );
                }
                std::fs::remove_file(&flag).unwrap();
            }
            assert_eq!(
                store.reopen_after_deferred_checkpoint(None).unwrap(),
                ReopenOutcome::Reopened
            );
            assert!(!store.reopen_required());
            assert!(store.lookup_symbol("acknowledged").is_ok());
            assert!(
                store.lookup_symbol("uncertain").is_ok(),
                "the failed fsync had already appended a replayable commit"
            );
            assert!(store.lookup_symbol("refused").is_err());
            store
                .insert_symbol(&bulk_copy_symbol("after-recovery"))
                .unwrap();
            drop(store);
            let reopened = GraphStore::open(&path).unwrap();
            for uid in ["acknowledged", "uncertain", "after-recovery"] {
                assert!(reopened.lookup_symbol(uid).is_ok(), "missing {uid}");
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("wal-sync-fault.so");
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wal-sync-fault.c");
        let status = std::process::Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(source)
            .args(["-ldl", "-o"])
            .arg(&shim)
            .status()
            .unwrap();
        assert!(status.success(), "compile test WAL sync shim");
        for mode in ["transient", "persistent"] {
            let root = dir.path().join(mode);
            std::fs::create_dir(&root).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "db::wal_recovery_arm_tests::commit_wal_sync_failure_is_reported_as_outcome_unknown",
                    "--nocapture",
                ])
                .env(CHILD, &root)
                .env("LD_PRELOAD", &shim)
                .env("NW_FAULT_ACTIVE_WAL", root.join("db.lbug.wal"))
                .env("NW_FAULT_FLAG", root.join("fail"))
                .env("NW_FAULT_LOG", root.join("fault.log"))
                .env("NESTWEAVER_LBUG_AUTO_CHECKPOINT", "0")
                .env_remove("NW_FAULT_ONCE")
                .env_remove("NW_FAULT_MODE");
            if mode == "transient" {
                child.env("NW_FAULT_ONCE", "1");
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!("{mode}: {stdout}\n{stderr}");
            assert!(output.status.success(), "{mode} fault witness failed");
            assert!(
                stdout.contains("1 passed"),
                "child did not execute the test"
            );
        }
    }

    /// This deliberately constructed fixture has an independent acknowledged
    /// boundary, unlike a production WAL. All replay attempts use copies.
    #[cfg(target_os = "linux")]
    #[test]
    fn strict_torn_wal_copy_preserves_only_the_acknowledged_fixture_prefix() {
        const CHILD: &str = "NW_TORN_WAL_FAULT_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = std::path::PathBuf::from(root);
            let original = root.join("original");
            std::fs::create_dir(&original).unwrap();
            let path = original.join("db.lbug");
            let wal = path.with_added_extension("wal");
            let raw =
                lbug::Database::new(&path, bounded_system_config().auto_checkpoint(false)).unwrap();
            let connection = lbug::Connection::new(&raw).unwrap();
            connection
                .query("CREATE NODE TABLE T(k STRING, PRIMARY KEY(k))")
                .unwrap();
            connection.query("CHECKPOINT").unwrap();
            connection.query("CREATE (:T {k: 'acknowledged'})").unwrap();
            let boundary = std::fs::metadata(&wal).unwrap().len();
            assert!(boundary > 0);
            std::fs::write(root.join("fail"), b"fail").unwrap();
            let incomplete = "incomplete".repeat(1000);
            let query = format!("CREATE (:T {{k: '{incomplete}'}})");
            let error = connection.query(&query).unwrap_err();
            assert_eq!(
                classify_checkpoint_failure(&error.to_string()),
                Some(CheckpointFailure::WalPoisoned)
            );
            drop(connection);
            drop(raw);
            let length = std::fs::metadata(&wal).unwrap().len();
            assert!(
                length > boundary + 2,
                "the torn append must leave bytes after the measured boundary"
            );
            let fault = std::fs::read_to_string(root.join("fault.log")).unwrap();
            assert!(fault.contains(&format!("offset={boundary} ")), "{fault}");
            eprintln!("acknowledged boundary={boundary}, partial WAL bytes={length}, {fault}");

            let snapshot = |directory: &std::path::Path| {
                std::fs::read_dir(directory)
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        let bytes = std::fs::read(entry.path()).unwrap();
                        (entry.file_name(), blake3::hash(&bytes))
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let original_hashes = snapshot(&original);
            eprintln!("original file hashes: {original_hashes:?}");
            for variant in ["strict", "inside-tail", "mid-log", "acknowledged-prefix"] {
                let copy = root.join(variant);
                std::fs::create_dir(&copy).unwrap();
                for file in original_hashes.keys() {
                    std::fs::copy(original.join(file), copy.join(file)).unwrap();
                }
                let db = copy.join("db.lbug");
                let log = db.with_added_extension("wal");
                match variant {
                    "inside-tail" => std::fs::OpenOptions::new()
                        .write(true)
                        .open(&log)
                        .unwrap()
                        .set_len(boundary + (length - boundary) / 2)
                        .unwrap(),
                    "mid-log" => {
                        let mut bytes = std::fs::read(&log).unwrap();
                        // Test corruption of the acknowledged prefix independently
                        // of the torn tail; the prefix alone must still refuse.
                        bytes.truncate(boundary as usize);
                        bytes[(boundary / 2) as usize] ^= 0xff;
                        std::fs::write(&log, bytes).unwrap();
                    }
                    "acknowledged-prefix" => std::fs::OpenOptions::new()
                        .write(true)
                        .open(&log)
                        .unwrap()
                        .set_len(boundary)
                        .unwrap(),
                    _ => {}
                }
                let replay =
                    lbug::Database::new(&db, bounded_system_config().auto_checkpoint(false));
                if variant == "acknowledged-prefix" {
                    let db = replay.unwrap();
                    let connection = lbug::Connection::new(&db).unwrap();
                    let rows: Vec<_> = connection
                        .query("MATCH (t:T) RETURN t.k")
                        .unwrap()
                        .collect::<Result<_, _>>()
                        .unwrap();
                    assert_eq!(rows, vec![vec![lbug::Value::String("acknowledged".into())]]);
                    eprintln!(
                        "strict replay of the independently recorded prefix returned the sole acknowledged row"
                    );
                } else {
                    let error = replay.expect_err("strict replay must refuse corrupted copy");
                    eprintln!("{variant} refused: {error}");
                }
                assert_eq!(
                    snapshot(&original),
                    original_hashes,
                    "original fixture changed"
                );
            }
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let shim = root.path().join("wal-sync-fault.so");
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wal-sync-fault.c");
        assert!(
            std::process::Command::new("cc")
                .args(["-shared", "-fPIC"])
                .arg(source)
                .args(["-ldl", "-o"])
                .arg(&shim)
                .status()
                .unwrap()
                .success()
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db::wal_recovery_arm_tests::strict_torn_wal_copy_preserves_only_the_acknowledged_fixture_prefix",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("LD_PRELOAD", shim)
            .env(
                "NW_FAULT_ACTIVE_WAL",
                root.path().join("original/db.lbug.wal"),
            )
            .env("NW_FAULT_FLAG", root.path().join("fail"))
            .env("NW_FAULT_LOG", root.path().join("fault.log"))
            .env("NW_FAULT_ONCE", "1")
            .env("NW_FAULT_MODE", "short-write")
            .output()
            .unwrap();
        eprintln!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    pub(super) fn bulk_copy_symbol(uid: &str) -> nestweaver_schema::Symbol {
        nestweaver_schema::Symbol {
            uid: uid.to_string(),
            name: uid.to_string(),
            kind: nestweaver_schema::SymbolKind::Function,
            repo_uid: "repo:copy".to_string(),
            file_path: "src/a.ts".to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("function {uid}()"),
            summary: None,
            content_hash: "hash".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: nestweaver_schema::Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    /// The acknowledged rows must survive without relying on the database
    /// destructor to perform a final checkpoint. Both the original crash
    /// image and a hash-verified independent copy take the normal strict
    /// store-open path.
    #[test]
    fn acknowledged_bulk_rows_survive_strict_reopen_with_both_checkpoint_policies() {
        use nestweaver_schema::{EdgeType, File, ResolvedEdge};
        use std::collections::{BTreeMap, BTreeSet};
        use std::path::Path;

        const CHILD: &str = "NW_TEST_ACKNOWLEDGED_BULK_CHILD";
        let assert_graph = |store: &GraphStore| {
            assert_eq!(
                store.count_symbols().unwrap(),
                4,
                "every acknowledged symbol must survive"
            );
            for uid in ["autocommit", "caller", "callee", "logged-suffix"] {
                assert_eq!(store.lookup_symbol(uid).unwrap().uid, uid);
            }
            let conn = store.conn().unwrap();
            let memberships: BTreeSet<_> = conn
                .query("MATCH (f:File)-[:FILE_HAS_SYMBOL]->(s:Symbol) RETURN f.uid, s.uid")
                .unwrap()
                .map(|row| {
                    (
                        crate::read::extract_string(&row, 0).unwrap(),
                        crate::read::extract_string(&row, 1).unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                memberships,
                BTreeSet::from([
                    ("file:copy".to_owned(), "caller".to_owned()),
                    ("file:copy".to_owned(), "callee".to_owned()),
                ])
            );
            let calls: Vec<_> = conn
                .query("MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) RETURN a.uid, b.uid, r.confidence")
                .unwrap()
                .collect();
            assert_eq!(
                calls,
                vec![vec![
                    lbug::Value::String("caller".into()),
                    lbug::Value::String("callee".into()),
                    lbug::Value::Float(0.75),
                ]]
            );
        };
        if let Some(path) = std::env::var_os(CHILD) {
            let path = Path::new(&path);
            let store = GraphStore::create(path).unwrap();
            let expected_threshold = if std::env::var("NESTWEAVER_LBUG_AUTO_CHECKPOINT").is_ok() {
                i64::MAX
            } else {
                16 * 1024 * 1024 // pinned engine default
            };
            {
                let conn = store.conn().unwrap();
                let row = conn
                    .query("CALL current_setting('auto_checkpoint') RETURN *")
                    .unwrap()
                    .next()
                    .unwrap();
                assert_eq!(row, vec![lbug::Value::String("True".into())]);
                let row = conn
                    .query("CALL current_setting('checkpoint_threshold') RETURN *")
                    .unwrap()
                    .next()
                    .unwrap();
                assert_eq!(
                    row,
                    vec![lbug::Value::String(expected_threshold.to_string())]
                );
            }

            // Exercise COPY both as an autocommit statement and at the
            // actual index transaction boundary (symbols, files, and edges).
            store
                .batch_insert_symbols(&[bulk_copy_symbol("autocommit")])
                .unwrap();
            let conn = store.begin_transaction().unwrap();
            GraphStore::batch_insert_files_on(
                &conn,
                &[File {
                    uid: "file:copy".into(),
                    path: "src/a.ts".into(),
                    repo_uid: "repo:copy".into(),
                    content_hash: "hash".into(),
                }],
            )
            .unwrap();
            GraphStore::batch_insert_symbols_on(
                &conn,
                &[bulk_copy_symbol("caller"), bulk_copy_symbol("callee")],
            )
            .unwrap();
            GraphStore::batch_insert_file_symbol_edges_on(
                &conn,
                &[("file:copy", "caller"), ("file:copy", "callee")],
            )
            .unwrap();
            GraphStore::batch_insert_edges_on(
                &conn,
                &[ResolvedEdge {
                    source_uid: "caller".into(),
                    target_uid: "callee".into(),
                    edge_type: EdgeType::Calls,
                    confidence: 0.75,
                    link_type: None,
                    evidence: Vec::new(),
                }],
            )
            .unwrap();
            store.commit_transaction(&conn).unwrap();
            drop(conn);

            // An ordinary WAL-logged mutation need not checkpoint, even
            // after a mandatory COPY checkpoint. Verify the strict replay
            // also preserves this suffix rather than just checkpointed data.
            let checkpoint_hash = blake3::hash(&std::fs::read(path).unwrap());
            store
                .insert_symbol(&bulk_copy_symbol("logged-suffix"))
                .unwrap();
            assert_eq!(
                blake3::hash(&std::fs::read(path).unwrap()),
                checkpoint_hash,
                "ordinary low-volume commit unexpectedly checkpointed"
            );
            let wal = path.with_added_extension("wal");
            assert!(std::fs::metadata(wal).unwrap().len() > 0);
            assert_graph(&store);
            eprintln!("acknowledged all rows with graph hash {checkpoint_hash}");
            // Bypass every destructor and force-checkpoint-on-close path.
            // This is a dedicated disposable subprocess with no live service.
            unsafe { libc::_exit(0) };
        }

        let root = tempfile::tempdir().unwrap();
        let snapshot = |directory: &Path| {
            std::fs::read_dir(directory)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let bytes = std::fs::read(entry.path()).unwrap();
                    (entry.file_name(), (bytes.len(), blake3::hash(&bytes)))
                })
                .collect::<BTreeMap<_, _>>()
        };
        for policy in ["default", "off"] {
            let original = root.path().join(format!("{policy}-original"));
            let copy = root.path().join(format!("{policy}-copy"));
            std::fs::create_dir(&original).unwrap();
            std::fs::create_dir(&copy).unwrap();
            let path = original.join("db.lbug");
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "db::wal_recovery_arm_tests::acknowledged_bulk_rows_survive_strict_reopen_with_both_checkpoint_policies",
                    "--nocapture",
                ])
                .env(CHILD, &path)
                .env_remove("NESTWEAVER_LBUG_AUTO_CHECKPOINT");
            if policy == "off" {
                command.env("NESTWEAVER_LBUG_AUTO_CHECKPOINT", "0");
            }
            let output = command.output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{policy}: {stderr}");
            assert!(
                stderr.contains("acknowledged all rows"),
                "{policy}: {stderr}"
            );
            eprintln!("{policy}: {stderr}");

            let original_hashes = snapshot(&original);
            assert!(original_hashes.contains_key(std::ffi::OsStr::new("db.lbug.wal")));
            eprintln!("{policy} intact crash image bytes and BLAKE3: {original_hashes:?}");
            for name in original_hashes.keys() {
                std::fs::copy(original.join(name), copy.join(name)).unwrap();
            }
            assert_eq!(snapshot(&copy), original_hashes);
            let copied_db = copy.join("db.lbug");
            crate::engine_format::restamp_after_copy(&copied_db).unwrap();
            let rebound = snapshot(&copy);
            for (name, hash) in &original_hashes {
                if name != "db.lbug.engine-format" {
                    assert_eq!(&rebound[name], hash, "{policy}: {name:?}");
                }
            }
            assert_graph(&GraphStore::open(&copied_db).unwrap());
            assert_eq!(snapshot(&original), original_hashes);
            assert_graph(&GraphStore::open(&path).unwrap());
        }
    }

    /// The real engine, no NestWeaver code: a COPY whose forced checkpoint
    /// fails reports "committed … durable", its rows are visible on the
    /// handle, and a reopen loses every one of them. This is why a COPY's
    /// deferred checkpoint cannot be reported as committed.
    #[test]
    fn the_engine_loses_a_bulk_copy_whose_forced_checkpoint_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw.lbug");
        let csv = dir.path().join("rows.csv");
        std::fs::write(&csv, "k\na\nb\nc\n").unwrap();
        let count = |db: &lbug::Database| -> i64 {
            let conn = lbug::Connection::new(db).unwrap();
            let mut rows = conn.query("MATCH (t:T) RETURN count(t)").unwrap();
            match rows.next().unwrap().unwrap().remove(0) {
                lbug::Value::Int64(n) => n,
                other => panic!("count returned {other:?}"),
            }
        };
        {
            let db = lbug::Database::new(&path, bounded_system_config()).unwrap();
            let conn = lbug::Connection::new(&db).unwrap();
            conn.query("CREATE NODE TABLE T(k STRING, PRIMARY KEY(k))")
                .unwrap();
            conn.query("CHECKPOINT").unwrap();
            std::fs::write(format!("{}.wal.checkpoint", path.display()), b"").unwrap();
            let message = match conn.query(&format!(
                "COPY T FROM '{}' (HEADER=true, PARALLEL=FALSE)",
                csv.display()
            )) {
                Ok(_) => panic!("the forced checkpoint must refuse over a pending frozen log"),
                Err(error) => error.to_string(),
            };
            assert_eq!(
                classify_checkpoint_failure(&message),
                Some(CheckpointFailure::ForcedCheckpointFailed),
                "{message}"
            );
            drop(conn);
            assert_eq!(
                count(&db),
                3,
                "the copied rows are visible before the reopen"
            );
        }
        let db = lbug::Database::new(&path, bounded_system_config()).unwrap();
        assert_eq!(
            count(&db),
            0,
            "the engine said the COPY was durable; the reopen kept none of its rows"
        );
    }

    /// Through the store: a COPY whose checkpoint the engine defers is a
    /// FAILURE, autocommitted or inside an explicit transaction, never an
    /// error that reads as committed. The reopen is still flagged, and after
    /// it the rows are gone, exactly as the error said.
    #[test]
    fn the_store_reports_a_bulk_copy_whose_checkpoint_fails_as_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let store = GraphStore::create(&db).unwrap();
        store.checkpoint().unwrap();
        let frozen = dir.path().join("brain.lbug.wal.checkpoint");

        std::fs::write(&frozen, b"").unwrap();
        let error = store
            .batch_insert_symbols(&[bulk_copy_symbol("autocommit")])
            .expect_err("a COPY whose checkpoint failed was not written");
        assert!(!error.is_committed_despite_error(), "{error}");
        assert!(error.to_string().contains("NOT made durable"), "{error}");
        assert_eq!(
            store.reopen_reason(),
            Some(ReopenReason::BulkCopyNotDurable)
        );
        store.flag_frozen_wal_pending();
        assert_eq!(
            store.reopen_reason(),
            Some(ReopenReason::BulkCopyNotDurable)
        );
        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::Reopened
        );
        assert_eq!(
            store.count_symbols().unwrap(),
            0,
            "the reopen dropped the rows"
        );

        std::fs::write(&frozen, b"").unwrap();
        let conn = store.begin_transaction().unwrap();
        GraphStore::batch_insert_symbols_on(&conn, &[bulk_copy_symbol("explicit")]).unwrap();
        let error = store
            .commit_transaction(&conn)
            .expect_err("the COMMIT of a transaction that ran a COPY is not durable");
        drop(conn);
        assert!(!error.is_committed_despite_error(), "{error}");
        assert!(store.reopen_required());
        // Reopen checkpointing every commit, so the counterweight's ordinary
        // write meets the same refused checkpoint a COPY forces.
        super::CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(true));
        let reopened = store.reopen_after_deferred_checkpoint(None);
        super::CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(false));
        assert_eq!(reopened.unwrap(), ReopenOutcome::Reopened);
        assert_eq!(store.count_symbols().unwrap(), 0);

        // Counterweight: the same failure after a write the log holds is still
        // committed, and survives the reopen.
        std::fs::write(&frozen, b"").unwrap();
        store
            .insert_symbol(&bulk_copy_symbol("logged"))
            .expect("a logged write whose checkpoint was deferred committed");
        assert!(
            !store.reopen_required(),
            "automatic checkpoint failures are reported by the probe"
        );
        assert_eq!(
            store.probe_checkpoint_state().map(|probe| probe.0),
            Some(true)
        );
        store.flag_frozen_wal_pending();
        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::Reopened
        );
        assert_eq!(store.count_symbols().unwrap(), 1);
        assert_eq!(
            super::statement_effect("copy Symbol FROM '/x.csv' (HEADER=true)"),
            super::StatementEffect::BulkCopy
        );
        assert_eq!(
            super::statement_effect("COPY (MATCH (n) RETURN n) TO '/x.csv'"),
            super::StatementEffect::Other
        );
    }

    /// The recovery the flag asks for: close and reopen the handle in place.
    /// The pending frozen log is recovered by the engine's own open, a later
    /// checkpoint succeeds, committed data survives, and the reopen never
    /// happens while a connection is open.
    #[test]
    fn a_flagged_store_reopens_in_place_and_checkpoints_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let store = GraphStore::create(&db).unwrap();
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:kept".to_string(),
                url: "file:///kept".to_string(),
                indexed_sha: "x".to_string(),
                staleness_commits_behind: 0,
                instance_id: "default".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::NotNeeded
        );
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"").unwrap();
        assert!(store.checkpoint().is_err());
        assert!(store.reopen_required());

        {
            let _open = store.conn().unwrap();
            assert_eq!(
                store.reopen_after_deferred_checkpoint(None).unwrap(),
                ReopenOutcome::Busy,
                "never swap the handle under an open connection"
            );
            assert!(store.reopen_required());
        }

        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::Reopened
        );
        assert!(!store.reopen_required());
        store
            .checkpoint()
            .expect("a checkpoint after the reopen must succeed");
        assert!(!dir.path().join("brain.lbug.wal.checkpoint").exists());
        let repos = store.list_repos(None).unwrap();
        assert!(
            repos.iter().any(|repo| repo.uid == "repo:kept"),
            "{repos:?}"
        );
    }

    #[test]
    fn a_write_over_a_pending_frozen_log_is_recovered_by_reopen() {
        super::CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(true));
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let store = GraphStore::create(&db).unwrap();
        super::CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(false));
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"").unwrap();
        let repo = nestweaver_schema::Repo {
            uid: "repo:once".to_string(),
            url: "file:///once".to_string(),
            indexed_sha: "x".to_string(),
            staleness_commits_behind: 0,
            instance_id: "default".to_string(),
            name: None,
            root_path: None,
        };
        store
            .insert_repo(&repo)
            .expect("a committed write must not be reported as failed");
        assert!(!store.reopen_required());
        assert_eq!(
            store.probe_checkpoint_state().map(|probe| probe.0),
            Some(true)
        );
        store.flag_frozen_wal_pending();
        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::Reopened
        );
        assert!(!store.reopen_required());
        let repos = store.list_repos(None).unwrap();
        assert_eq!(
            repos.iter().filter(|row| row.uid == "repo:once").count(),
            1,
            "{repos:?}"
        );
    }

    /// A reopen that fails leaves the handle closed with the reason recorded
    /// (surfaced by brain_status), keeps the flag, and the next attempt
    /// recovers. A missing file is never recreated by a reopen.
    #[cfg(unix)]
    #[test]
    fn a_failed_reopen_is_retried_and_never_creates_a_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let store = GraphStore::create(&db).unwrap();
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"").unwrap();
        assert!(store.checkpoint().is_err());

        let moved = dir.path().join("moved.lbug");
        std::fs::rename(&db, &moved).unwrap();
        assert!(store.reopen_after_deferred_checkpoint(None).is_err());
        assert!(!db.exists(), "a reopen must never create a database");
        assert!(store.reopen_required());
        assert!(store.reopen_failure().is_some());
        let closed = store
            .conn()
            .err()
            .expect("closed while reopening")
            .to_string();
        assert!(closed.contains("retried automatically"), "{closed}");
        std::fs::rename(&moved, &db).unwrap();

        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = store.reopen_after_deferred_checkpoint(None);
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(denied.is_err(), "{denied:?}");

        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::Reopened
        );
        assert!(store.reopen_failure().is_none());
        store
            .checkpoint()
            .expect("checkpoint after the recovered reopen");
    }

    /// A new database is claimed for this engine before the engine writes it,
    /// on every path that creates one, including a recovery retry; and if the
    /// claim cannot be recorded, nothing is created.
    #[test]
    fn a_new_database_is_stamped_on_every_create_path_or_not_created_at_all() {
        // Recovery retry: a foreign frozen log beside a path with no database
        // sends the first open through the stale-checkpoint arm.
        let other = tempfile::tempdir().unwrap();
        let other_db = other.path().join("other.lbug");
        let other_store = GraphStore::create(&other_db).unwrap();
        other_store
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:other".to_string(),
                url: "file:///other".to_string(),
                indexed_sha: "x".to_string(),
                staleness_commits_behind: 0,
                instance_id: "default".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        let foreign_log = std::fs::read(format!("{}.wal", other_db.display())).unwrap();
        drop(other_store);
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        std::fs::write(format!("{}.wal.checkpoint", db.display()), &foreign_log).unwrap();
        let authority = acquire_db_write_lease(&db).unwrap();
        drop(GraphStore::create_with_authority(&db, &authority).unwrap());
        assert!(
            crate::engine_format::sidecar_path(&db).exists(),
            "the retry path must carry the engine-format claim too"
        );
        drop(authority);

        // Unrecordable claim: no database is created.
        let blocked = dir.path().join("blocked.lbug");
        std::fs::create_dir(crate::engine_format::sidecar_path(&blocked)).unwrap();
        let error = GraphStore::create(&blocked).err().expect("must refuse");
        assert!(
            error.to_string().contains("storage-engine format"),
            "{error}"
        );
        assert!(
            !blocked.exists() || std::fs::metadata(&blocked).unwrap().len() == 0,
            "no database may be created without its engine-format claim"
        );
    }

    #[test]
    fn a_committed_write_with_return_is_never_mistaken_for_an_empty_result() {
        super::CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(true));
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let store = GraphStore::create(&db).unwrap();
        super::CHECKPOINT_EVERY_COMMIT.with(|flag| flag.set(false));
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"").unwrap();
        let conn = store.conn().unwrap();
        assert_eq!(
            conn.query("CREATE (m:Meta {key: 'probe', value: 'v'}) RETURN m.key")
                .unwrap()
                .count(),
            1
        );
        drop(conn);
        let conn = store.conn().unwrap();
        let rows: Vec<_> = conn
            .query("MATCH (m:Meta) WHERE m.key = 'probe' RETURN m.value")
            .unwrap()
            .collect();
        assert_eq!(rows.len(), 1, "the write committed exactly once");
    }

    /// The hold-off never parks an async executor: a connection taken on a
    /// current-thread runtime does not wait for it, and one taken on a
    /// multi-thread worker waits inside `block_in_place` without stalling the
    /// runtime's other tasks.
    #[test]
    fn the_hold_off_never_parks_an_async_executor_thread() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(GraphStore::create(&dir.path().join("brain.lbug")).unwrap());
        // Hold new connections off for 2 s from another thread, as an
        // escalated reopen would.
        let hold_for_two_seconds = |store: &Arc<GraphStore>| {
            let store = Arc::clone(store);
            let (armed, ready) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _hold = store.db.hold_off_new_connections();
                armed.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(2));
            });
            ready.recv().unwrap();
        };

        hold_for_two_seconds(&store);
        let current = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let started = Instant::now();
        current.block_on(async { drop(store.conn().unwrap()) });
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "a current-thread executor must not wait out the hold-off"
        );

        // One worker: if the waiting task parked it, nothing else could run.
        let multi = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        while store
            .db
            .holding_off
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        hold_for_two_seconds(&store);
        let started = Instant::now();
        let finished_other_work = multi.block_on(async {
            let waiter_store = Arc::clone(&store);
            let waiter = tokio::spawn(async move { drop(waiter_store.conn().unwrap()) });
            tokio::task::yield_now().await;
            let other = tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Instant::now()
            });
            let done = other.await.unwrap();
            waiter.await.unwrap();
            done
        });
        assert!(
            finished_other_work.duration_since(started) < Duration::from_millis(1500),
            "other tasks must keep running while a worker waits out the hold-off"
        );
    }

    /// Readers that keep a connection open at every moment starve the
    /// non-blocking reopen. The escalated reopen holds off NEW connections for
    /// a bounded window, the open ones finish, and the reopen gets in, while
    /// the readers carry on afterwards.
    #[test]
    fn continuously_overlapping_readers_cannot_starve_the_escalated_reopen() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("brain.lbug");
        let store = Arc::new(GraphStore::create(&db).unwrap());
        std::fs::write(dir.path().join("brain.lbug.wal.checkpoint"), b"").unwrap();
        assert!(store.checkpoint().is_err());
        assert!(store.reopen_required());

        let stop = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let readers: Vec<_> = (0..4)
            .map(|index| {
                let store = Arc::clone(&store);
                let stop = Arc::clone(&stop);
                let reads = Arc::clone(&reads);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(7 * index));
                    while !stop.load(Ordering::SeqCst) {
                        let conn = store.conn().unwrap();
                        conn.query("MATCH (m:Meta) RETURN count(*)").unwrap();
                        reads.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        drop(conn);
                    }
                })
            })
            .collect();
        // Let the readers overlap first.
        while reads.load(Ordering::SeqCst) < 8 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            store.reopen_after_deferred_checkpoint(None).unwrap(),
            ReopenOutcome::Busy,
            "the non-blocking attempt is starved by the overlapping readers"
        );
        let started = std::time::Instant::now();
        let outcome = store
            .reopen_after_deferred_checkpoint_waiting(None, std::time::Duration::from_secs(10))
            .unwrap();
        assert_eq!(outcome, ReopenOutcome::Reopened);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let before = reads.load(Ordering::SeqCst);
        while reads.load(Ordering::SeqCst) < before + 4 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        stop.store(true, Ordering::SeqCst);
        for reader in readers {
            reader.join().unwrap();
        }
        store
            .checkpoint()
            .expect("checkpoint after the escalated reopen");
    }

    /// An interrupted checkpoint that recovery could not finish: a resource
    /// problem ONLY when the wrapped cause says so; otherwise the cause is
    /// relayed without a verdict. Never the corrupt-log runbook, whose
    /// move-aside would discard the frozen log's committed records.
    #[test]
    fn a_recovery_checkpoint_failure_claims_a_resource_problem_only_on_its_evidence() {
        for (cause, resource) in [
            (
                "Buffer manager exception: Unable to allocate memory! The buffer pool is full \
                 and no memory could be freed!",
                true,
            ),
            (
                "IO exception: Cannot write to file: No space left on device",
                true,
            ),
            (
                "Corrupted wal file. Read out invalid WAL record type.",
                false,
            ),
        ] {
            let message = format!(
                "Checkpoint exception: Failed while completing an interrupted checkpoint \
                 during recovery: {cause}"
            );
            assert_eq!(
                classify_checkpoint_failure(&message),
                Some(CheckpointFailure::RecoveryCheckpointInterrupted),
                "{message}"
            );
            assert!(
                crate::error::classify_engine_corruption(&message).is_none(),
                "{message}"
            );
            let disclosure =
                crate::error::recovery_checkpoint_disclosure(Path::new("/x/brain.lbug"), &message);
            assert_eq!(
                disclosure.contains("ran out of a resource"),
                resource,
                "{disclosure}"
            );
            assert_eq!(
                disclosure.contains("NESTWEAVER_LBUG_BUFFER_POOL_BYTES"),
                resource,
                "{disclosure}"
            );
            assert!(!disclosure.contains("NOT corrupt"), "{disclosure}");
            assert!(disclosure.contains("Do NOT move"), "{disclosure}");
            assert!(
                disclosure.contains(cause.split(':').next().unwrap()),
                "{disclosure}"
            );
            assert!(
                crate::error::classify_engine_corruption(&disclosure).is_none(),
                "the disclosure itself must not re-classify as corruption: {disclosure}"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod backing_file_tests {
    use super::GraphStore;

    #[test]
    fn nonblocking_admission_refuses_deleted_and_replaced_files() {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("g.lbug");
            let store = GraphStore::open_or_create(&db).unwrap();
            if replace {
                let copy = dir.path().join("copy.lbug");
                std::fs::copy(&db, &copy).unwrap();
                std::fs::rename(copy, &db).unwrap();
            } else {
                std::fs::remove_file(&db).unwrap();
            }
            assert!(store.try_acquire_index_publication_lease().is_err());
        }
    }

    #[test]
    fn queued_publication_rechecks_backing_file_after_wait() {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("g.lbug");
            let store = GraphStore::open_or_create(&db).unwrap();
            let owner = store.acquire_index_publication_lease().unwrap();
            std::thread::scope(|scope| {
                let waiter = scope.spawn(|| store.acquire_index_publication_lease().map(drop));
                assert!(
                    store.wait_for_index_publication_waiters(1, std::time::Duration::from_secs(5))
                );
                if replace {
                    let copy = dir.path().join("copy.lbug");
                    std::fs::copy(&db, &copy).unwrap();
                    std::fs::rename(copy, &db).unwrap();
                } else {
                    std::fs::remove_file(&db).unwrap();
                }
                drop(owner);
                assert!(waiter.join().unwrap().is_err());
            });
            assert_eq!(store.index_publication_waiter_count(), 0);
        }
    }

    /// QA: a daemon whose database directory was `rm -rf`'d kept writing to
    /// the unlinked inode and reported success. A publication now refuses.
    #[test]
    fn a_deleted_database_file_refuses_publication() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("g.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        store.verify_backing_file().unwrap();
        drop(store.acquire_index_publication_lease().unwrap());

        std::fs::remove_file(&db).unwrap();
        let error = store.verify_backing_file().unwrap_err().to_string();
        assert!(error.contains("was deleted"), "{error}");
        let error = store
            .acquire_index_publication_lease()
            .expect_err("an orphaned store must not publish")
            .to_string();
        assert!(error.contains("orphaned"), "{error}");
    }

    #[test]
    fn a_replaced_database_file_refuses_publication() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("g.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let copy = dir.path().join("copy.lbug");
        std::fs::copy(&db, &copy).unwrap();
        std::fs::rename(&copy, &db).unwrap();
        let error = store.verify_backing_file().unwrap_err().to_string();
        assert!(error.contains("was replaced"), "{error}");
    }

    #[test]
    fn an_in_memory_store_always_passes() {
        GraphStore::in_memory()
            .unwrap()
            .verify_backing_file()
            .unwrap();
    }
}
