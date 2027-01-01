//! File watcher for live incremental code re-indexing.
//!
//! Watches supported source files and the exact config/extends paths probed by
//! resolver workspace discovery. Config-only live edits revisit eligible callers;
//! unrelated JSON is not a source input. Startup compares the resolver inputs
//! used by the graph with the current inputs and replays config-only drift.
//! Manifest events retain their separate derivation/debt policy.
//! Uses a 2-second debounce window to batch rapid saves into a single
//! re-index pass. On each trigger the changed files are re-parsed: new
//! or modified files get their symbols replaced via delete + re-insert;
//! deleted files have their symbols and File node removed.
//!
//! Threading model mirrors `BrainWatcher`: synchronous + blocking. The
//! caller owns the thread (the CLI `watch` command runs it in the
//! foreground).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use nestweaver_parser::detect_language;
use nestweaver_store::{GraphScope, GraphStore};
use notify::Event;

use crate::content_reader::ContentReader;
use crate::index::is_minified_or_bundled;
use crate::watch_tree::TreeWatch;
use crate::watcher::{
    RawWatchResult, ShutdownHandle, WatchMutationLease, WatchMutationLeaseFactory,
    WatchMutationRefused, WatchReceive, event_should_be_queued, receive_debounced_paths,
};

/// Live file-watcher for a code repository. Construct via `new`, then
/// call `run` — it blocks until `stop()` is signalled or the watcher
/// hits a fatal error.
pub struct CodeWatcher {
    db_path: PathBuf,
    repo_root: PathBuf,
    instance_id: String,
    stop_flag: Arc<AtomicBool>,
    /// Retain committed repair paths even if their durable debt cannot be
    /// written. A running watcher retries them until complete reconciliation;
    /// restart recovery additionally depends on successful durable persistence.
    committed_replay_paths: std::sync::Mutex<Vec<PathBuf>>,
    mutation_lease_factory: Option<WatchMutationLeaseFactory>,
    debounce: Duration,
    limits: crate::index_limits::IndexLimits,
    instance_config: Option<Arc<crate::InstanceConfig>>,
    ready_callback: Option<Box<dyn FnOnce() + Send>>,
    /// nw-664: first delay before retrying a failed startup reconciliation;
    /// doubles per failure up to [`crate::watcher::RECONCILE_RETRY_CAP`].
    reconcile_retry_base: Duration,
    /// nw-651 on Linux: directories the filesystem subscription could not
    /// cover (`watch_tree`), disclosed with the rest of this repo's debt.
    unwatched_dirs: Vec<(PathBuf, String)>,
    /// Run a debounced whole-graph cross-repo relinker beside the watcher
    /// (a direct `nestweaver watch`, which has no daemon to pay the debt its
    /// batches record).
    cross_repo_relink: Option<crate::cross_repo_links::CrossRepoRelinkTiming>,
    #[cfg(test)]
    ready_signal: Option<std::sync::mpsc::Sender<()>>,
    /// Test seam: subscribe as inotify would fail on an unreadable subtree.
    #[cfg(test)]
    emulate_inotify_watch: bool,
    #[cfg(test)]
    contract_plan_observer: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    batch_plan_observer: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Told when a batch or reconciliation fails to publish (`Some(error)`)
    /// and when one publishes again (`None`), so a supervisor can report a
    /// watcher that is alive but not indexing.
    batch_failure_reporter: Option<BatchFailureReporter>,
    background_reindex: Option<BackgroundReindex>,
}

type BackgroundReindex =
    Box<dyn Fn(&GraphStore, &str, usize, bool, bool, bool) -> anyhow::Result<bool> + Send + Sync>;

/// Receives a batch's publish error, or `None` once a batch publishes again.
type BatchFailureReporter = Box<dyn Fn(Option<&str>) + Send + Sync>;

/// The watcher's cross-repo relinker thread: signalled and joined on drop,
/// so it never outlives the watcher (nor writes after it returns).
struct RelinkerThread {
    shutdown: tokio::sync::watch::Sender<bool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for RelinkerThread {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug)]
enum WatchBatchOutcome {
    Unchanged,
    ManifestPending,
    Published {
        files_processed: usize,
    },
    PublishedPending {
        files_processed: usize,
        reason: anyhow::Error,
    },
    Skipped {
        reason: anyhow::Error,
    },
}

/// A batch abandoned before publication because the watcher is stopping.
#[derive(Debug, thiserror::Error)]
#[error("code watcher stopping; batch abandoned before publication (graph unchanged)")]
struct WatchBatchStopped;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct WatchOwnershipRefused(String);

enum PreparedPath {
    Replace(Box<PreparedCodeFile>),
    Delete { rel_path: String },
}

#[derive(Debug, PartialEq, Eq)]
struct BatchInputSnapshot {
    signatures: std::collections::BTreeMap<PathBuf, String>,
    files: Vec<PathBuf>,
}

impl BatchInputSnapshot {
    fn get(&self, path: &Path) -> Option<&String> {
        self.signatures.get(path)
    }
}

#[cfg(test)]
thread_local! {
    static RESOLVER_PROBE_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Hash-bound preparation reads. Every string consumed by parsing/resolution
/// belongs to the initial input signature; a swallowed mismatch still poisons
/// the plan, so A -> B -> A cannot regain publication authority.
struct PreparationReader<'a> {
    inner: &'a crate::content_reader::FilesystemReader,
    signatures: &'a BatchInputSnapshot,
    invalidated: AtomicBool,
}

fn preparation_relative_path(path: &Path) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => relative.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if relative.pop() => {}
            _ => return None,
        }
    }
    Some(relative)
}

/// Resolve event identity, including a missing symlink target, without reading
/// content. Callers must first retain FilesystemReader's containment verdict.
/// The result never grants read permission or replaces the logical signature.
fn resolver_config_event_path(
    root: &Path,
    logical: &Path,
) -> anyhow::Result<(PathBuf, HashSet<PathBuf>)> {
    use std::path::Component;
    let canonical_root = std::fs::canonicalize(root)?;
    let normalize = |path: &Path| -> anyhow::Result<PathBuf> {
        let mut normalized = PathBuf::new();
        for part in path.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    anyhow::ensure!(
                        normalized.pop(),
                        "config event path escapes filesystem root"
                    );
                }
                _ => normalized.push(part.as_os_str()),
            }
        }
        Ok(normalized)
    };
    let mut pending = logical.to_path_buf();
    let mut event_dependencies = HashSet::new();
    let mut hops = 0;
    'resolve: loop {
        let mut prefix = PathBuf::new();
        let mut parts = pending.components();
        while let Some(part) = parts.next() {
            match part {
                Component::CurDir => continue,
                Component::ParentDir => {
                    // Even when the final file canonicalizes elsewhere, the
                    // kernel requires this directory to exist before '..'.
                    if prefix.starts_with(&canonical_root) && prefix != canonical_root {
                        event_dependencies.insert(prefix.clone());
                    }
                    anyhow::ensure!(prefix.pop(), "config event path escapes filesystem root");
                    continue;
                }
                _ => prefix.push(part.as_os_str()),
            }
            match std::fs::symlink_metadata(&prefix) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    // Intermediate aliases can retarget without touching the
                    // final logical name or either physical target.
                    if prefix.starts_with(&canonical_root) {
                        event_dependencies.insert(prefix.clone());
                    }
                    hops += 1;
                    anyhow::ensure!(hops <= 40, "config event symlink hop limit exceeded");
                    let target = std::fs::read_link(&prefix)?;
                    let target = if target.is_absolute() {
                        target
                    } else {
                        prefix.parent().unwrap_or(Path::new("/")).join(target)
                    };
                    pending = target.join(parts.as_path());
                    continue 'resolve;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // All existing ancestors have been resolved, so the suffix
                    // is an absent dependency rather than a symlink inode.
                    let missing = prefix.join(parts.as_path());
                    let normalized = normalize(&missing)?;
                    anyhow::ensure!(
                        normalized.starts_with(&canonical_root),
                        "config event target escapes watcher root"
                    );
                    // Keep the first missing ancestor in the identity. The
                    // kernel rejects missing/../existing before traversing
                    // '..'; collapsing it would invent a readable input.
                    return Ok((missing, event_dependencies));
                }
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::ensure!(
            prefix.starts_with(&canonical_root),
            "config event target escapes watcher root"
        );
        return Ok((prefix, event_dependencies));
    }
}

fn readable_signature(signature: &str) -> Option<(&str, &str, u64)> {
    let mut fields = signature.strip_prefix("readable:")?.split(':');
    Some((fields.next()?, fields.next()?, fields.next()?.parse().ok()?))
}

impl PreparationReader<'_> {
    fn signature(&self, relative: &Path) -> Option<&str> {
        let relative = preparation_relative_path(relative)?;
        self.signatures
            .get(&self.inner.root().join(relative))
            .map(String::as_str)
    }

    fn reject(&self, relative: &Path) -> anyhow::Error {
        self.invalidated.store(true, Ordering::Release);
        anyhow::anyhow!(
            "watcher preparation read differs from initial input: {}",
            relative.display()
        )
    }

    fn verify(&self, relative: &Path, source: &str, raw: bool) -> anyhow::Result<()> {
        let expected = self
            .signature(relative)
            .and_then(readable_signature)
            .map(|(raw_hash, source_hash, _)| if raw { raw_hash } else { source_hash });
        anyhow::ensure!(
            expected == Some(crate::hash::blake3_hex(source).as_str()),
            "{}",
            self.reject(relative)
        );
        Ok(())
    }

    fn record_error(&self, relative: &Path, error: &anyhow::Error) {
        let signature = self.signature(relative);
        let same = if let Some(io) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        {
            signature
                == Some(format!("inaccessible:{:?}:{:?}", io.kind(), io.raw_os_error()).as_str())
                || (matches!(signature, None | Some("absent"))
                    && matches!(
                        io.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ))
        } else {
            (signature.is_some_and(|value| value.starts_with("oversized"))
                && error.is::<crate::content_reader::SourceTooLarge>())
                || (signature.is_some_and(|value| value.starts_with("binary:"))
                    && error.is::<crate::content_reader::BinarySource>())
        };
        if !same {
            self.invalidated.store(true, Ordering::Release);
        }
    }

    fn ensure_valid(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.invalidated.load(Ordering::Acquire),
            "watcher preparation consumed inputs outside its initial snapshot; batch must retry"
        );
        Ok(())
    }
}

impl ContentReader for PreparationReader<'_> {
    fn read_file(&self, relative: &Path) -> anyhow::Result<String> {
        match self.inner.read_file(relative) {
            Ok(source) => {
                self.verify(relative, &source, false)?;
                Ok(source)
            }
            Err(error) => {
                self.record_error(relative, &error);
                Err(error)
            }
        }
    }
    fn read_optional_file(&self, relative: &Path) -> anyhow::Result<Option<String>> {
        match self.inner.read_optional_file(relative) {
            Ok(Some(source)) => {
                self.verify(relative, &source, true)?;
                Ok(Some(source))
            }
            Ok(None) if matches!(self.signature(relative), None | Some("absent")) => Ok(None),
            Ok(None) => Err(self.reject(relative)),
            Err(error) => {
                self.record_error(relative, &error);
                Err(error)
            }
        }
    }
    fn list_files(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.signatures.files.clone())
    }
    fn file_meta_nanos(&self, relative: &Path) -> anyhow::Result<Option<(u64, u64)>> {
        let signature = self.signature(relative);
        if let Some((_, _, bytes)) = signature.and_then(readable_signature) {
            return Ok(Some((0, bytes)));
        }
        if let Some(bytes) = signature.and_then(|value| value.strip_prefix("oversized:")) {
            return Ok(Some((0, bytes.parse()?)));
        }
        match signature {
            Some(signature) if signature.starts_with("inaccessible:") => Err(anyhow::anyhow!(
                "initial watcher input is inaccessible: {}",
                relative.display()
            )),
            Some(signature) if signature.starts_with("binary:") => Ok(Some((0, 0))),
            _ => Ok(None),
        }
    }
    fn root(&self) -> &Path {
        self.inner.root()
    }
    fn version_id(&self) -> &str {
        self.inner.version_id()
    }
    fn max_source_file_bytes(&self) -> u64 {
        self.inner.max_source_file_bytes()
    }
    fn accepts_path(&self, relative: &Path) -> bool {
        self.inner.accepts_path(relative)
    }
    fn eligibility_fingerprint(&self) -> String {
        self.inner.eligibility_fingerprint()
    }
    fn unskipped_skip_dirs(&self) -> &HashSet<String> {
        self.inner.unskipped_skip_dirs()
    }
    fn skips_path(&self, relative: &Path) -> bool {
        self.inner.skips_path(relative)
    }
    fn has_file(&self, relative: &Path) -> bool {
        self.signature(relative)
            .is_some_and(|value| !matches!(value, "absent" | "excluded" | "not-file"))
    }
}

struct BatchMutationTimings {
    prepare_ms: u64,
    lease_wait_ms: u64,
    publication_started: Instant,
}

impl Drop for BatchMutationTimings {
    fn drop(&mut self) {
        tracing::info!(
            prepare_ms = self.prepare_ms,
            lease_wait_ms = self.lease_wait_ms,
            publication_ms = self.publication_started.elapsed().as_millis() as u64,
            "code watcher batch phase timings"
        );
    }
}

impl CodeWatcher {
    fn establish_graph_publication_with_io<'a>(
        &self,
        store: &'a GraphStore,
        io: &dyn crate::index::IndexEpilogueIo,
    ) -> Result<
        nestweaver_store::IndexPublicationLease<'a>,
        crate::index::DeletionReconciliationError,
    > {
        let lease = store.try_acquire_index_publication_lease()
            .map_err(|error| crate::index::DeletionReconciliationError::single(
                "code watcher batch", crate::index::DeletionReconciliationStage::IndexPublicationMarker,
                format!("try watcher publication lease: {error}"),
            ))?
            .ok_or_else(|| crate::index::DeletionReconciliationError::single(
                "code watcher batch", crate::index::DeletionReconciliationStage::IndexPublicationMarker,
                "another publisher owns the publication lease; watcher must retry without holding mutation ownership",
            ))?;
        crate::index::establish_index_publication_marker_on_lease(
            lease,
            Some(&self.db_path),
            "code watcher batch",
            io,
        )
    }

    fn finalize_graph_publication_with_io(
        &self,
        publication: nestweaver_store::IndexPublicationLease<'_>,
        io: &dyn crate::index::IndexEpilogueIo,
    ) -> Result<(), crate::index::DeletionReconciliationError> {
        crate::index::finalize_committed_index_for_scope_with_io(
            publication,
            Some(&self.db_path),
            "code watcher batch",
            io,
            Some(&GraphScope::unified()),
            true,
        )
    }

    pub fn new(
        db_path: impl Into<PathBuf>,
        repo_root: impl Into<PathBuf>,
        instance_id: impl Into<String>,
    ) -> Self {
        let repo_root: PathBuf = repo_root.into();
        let repo_root = std::fs::canonicalize(&repo_root).unwrap_or(repo_root);
        Self {
            db_path: db_path.into(),
            repo_root,
            instance_id: instance_id.into(),
            stop_flag: Arc::new(AtomicBool::new(false)),
            committed_replay_paths: std::sync::Mutex::new(Vec::new()),
            mutation_lease_factory: None,
            debounce: Duration::from_secs(2),
            limits: crate::index_limits::IndexLimits::default(),
            instance_config: None,
            ready_callback: None,
            reconcile_retry_base: crate::watcher::RECONCILE_RETRY_BASE,
            unwatched_dirs: Vec::new(),
            cross_repo_relink: None,
            #[cfg(test)]
            ready_signal: None,
            #[cfg(test)]
            emulate_inotify_watch: false,
            #[cfg(test)]
            contract_plan_observer: None,
            #[cfg(test)]
            batch_plan_observer: None,
            batch_failure_reporter: None,
            background_reindex: None,
        }
    }

    /// Delegate large catch-up work to the daemon after a durable enqueue.
    /// Returning false leaves the batch on the watcher's ordinary path.
    pub fn with_background_reindex(
        mut self,
        enqueue: impl Fn(&GraphStore, &str, usize, bool, bool, bool) -> anyhow::Result<bool>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.background_reindex = Some(Box::new(enqueue));
        self
    }

    fn delegate_reindex(
        &self,
        store: &GraphStore,
        repo_uid: &str,
        source_count: usize,
        source_events: bool,
        check_head: bool,
        startup_drift: bool,
    ) -> bool {
        let Some(enqueue) = &self.background_reindex else {
            return false;
        };
        match enqueue(
            store,
            repo_uid,
            source_count,
            source_events,
            check_head,
            startup_drift,
        ) {
            Ok(delegated) => delegated,
            Err(error) => {
                tracing::warn!(repo_uid, %error, "retaining code watcher batch after local enqueue failed");
                false
            }
        }
    }

    /// Report batch publication failures and recoveries. See
    /// `batch_failure_reporter`.
    pub fn with_batch_failure_reporter(
        mut self,
        reporter: impl Fn(Option<&str>) + Send + Sync + 'static,
    ) -> Self {
        self.batch_failure_reporter = Some(Box::new(reporter));
        self
    }

    fn report_batch(&self, failure: Option<&str>) {
        if let Some(reporter) = &self.batch_failure_reporter {
            reporter(failure);
        }
    }

    /// Called once startup has subscribed to the filesystem, published any
    /// cold snapshot and attempted the startup reconciliation (nw-664), so
    /// "ready" normally means the graph matches disk. A failed reconciliation
    /// does not withhold readiness: it is disclosed and retried. Dropping the
    /// watcher without invoking it means startup failed or was cancelled.
    pub fn with_ready_callback(mut self, ready: impl FnOnce() + Send + 'static) -> Self {
        self.ready_callback = Some(Box::new(ready));
        self
    }

    /// Test hook: make the recursive subscription fail the way Linux inotify
    /// does on an unreadable subdirectory (see `watch_tree`).
    /// Linux tests use real inotify instead, so the hook is unused there.
    #[cfg(test)]
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn emulating_inotify_watch(mut self) -> Self {
        self.emulate_inotify_watch = true;
        self
    }

    /// Test hook: shorten the startup-reconciliation retry backoff (nw-664).
    #[cfg(test)]
    fn with_reconcile_retry_base(mut self, base: Duration) -> Self {
        self.reconcile_retry_base = base;
        self
    }

    pub fn with_limits(mut self, limits: crate::index_limits::IndexLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_instance_config(mut self, config: Option<Arc<crate::InstanceConfig>>) -> Self {
        self.instance_config = config;
        self
    }

    /// Pay the cross-repo link debt this watcher's batches record with a
    /// debounced whole-graph relinker that lives as long as the watcher.
    /// Batches and the relinker's replace share one write gate (the
    /// installed mutation lease factory, or a process-local gate).
    pub fn with_cross_repo_relinker(
        mut self,
        timing: crate::cross_repo_links::CrossRepoRelinkTiming,
    ) -> Self {
        self.cross_repo_relink = Some(timing);
        self
    }

    fn reader_for(
        &self,
        repo_url: &str,
    ) -> anyhow::Result<crate::content_reader::FilesystemReader> {
        let mut reader =
            crate::content_reader::FilesystemReader::with_limits(&self.repo_root, self.limits);
        if let Some(config) = &self.instance_config {
            reader = reader
                .excluding(config.exclude_globs_for(repo_url, Some(&self.repo_root)))?
                .unskipping(config.unskip_names_for(repo_url, Some(&self.repo_root)));
        }
        Ok(reader)
    }

    /// A watch-first graph can claim this resolver only after proving that
    /// every eligible source in a complete inventory has its current hash.
    /// This witness is used only by the initial publication, never hot edits.
    fn record_initial_resolver_generation(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
    ) -> anyhow::Result<bool> {
        let reader = self.reader_for(repo_url)?.strict_enumeration();
        let files = reader.list_files()?;
        let indexed: std::collections::HashMap<_, _> =
            store.list_file_hashes_by_repo(r_uid)?.into_iter().collect();
        let mut expected = HashSet::new();
        for relative in files {
            let absolute = self.repo_root.join(&relative);
            if !is_supported_source(&absolute)
                || source_policy_exclusion(&reader, &self.repo_root, &absolute)?.is_some()
            {
                continue;
            }
            let source = match reader.read_file(&relative) {
                Ok(source) => source,
                Err(error)
                    if error
                        .downcast_ref::<crate::content_reader::BinarySource>()
                        .is_some()
                        || error
                            .downcast_ref::<crate::content_reader::SourceTooLarge>()
                            .is_some() =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let path = relative.to_string_lossy().into_owned();
            if indexed.get(&path) != Some(&crate::hash::blake3_hex(&source)) {
                return Ok(false);
            }
            expected.insert(path);
        }
        if indexed.keys().any(|path| !expected.contains(path)) {
            return Ok(false);
        }
        crate::resolver_generation::record_strict(&self.db_path, r_uid)?;
        Ok(true)
    }

    // Used only by `one_code_edit_settles_after_one_hot_batch`, which is
    // `#[cfg(target_os = "linux")]` because it depends on inotify coalescing
    // behaviour. macOS clippy therefore sees these as dead and, under
    // `-D warnings`, they were DELETED in 01c585b8 — which broke the Linux
    // build outright. The platform gate has to match the test's, not the
    // platform the lint happened to run on.
    // nw-664 review: the live-disclosure tests use it on every unix too, so
    // the gate follows theirs (a superset of the Linux test's).
    #[cfg(all(test, unix))]
    fn with_debounce_ms(mut self, debounce_ms: u64) -> Self {
        self.debounce = Duration::from_millis(debounce_ms);
        self
    }

    #[cfg(all(test, target_os = "linux"))]
    fn with_ready_signal(mut self, ready: std::sync::mpsc::Sender<()>) -> Self {
        self.ready_signal = Some(ready);
        self
    }

    /// Install an external RAII lease acquired once around each published
    /// mutation batch, including the inline after-change callback.
    pub fn with_mutation_lease_factory(mut self, factory: WatchMutationLeaseFactory) -> Self {
        self.mutation_lease_factory = Some(factory);
        self
    }

    fn acquire_mutation_lease(
        &self,
        label: &'static str,
    ) -> Result<Option<Box<dyn WatchMutationLease>>, anyhow::Error> {
        self.mutation_lease_factory
            .as_ref()
            .map(|factory| factory(label))
            .transpose()
    }

    /// Revalidate the binding after acquiring mutation ownership. A path
    /// collision check alone does not establish that its current Git metadata
    /// still belongs to the indexed repository.
    fn verified_registration(
        &self,
        store: &GraphStore,
        r_uid: &str,
    ) -> anyhow::Result<Option<crate::repo_head::RegisteredRoot>> {
        let Some(mut repo) = store.lookup_repo(r_uid)? else {
            let candidate = std::fs::canonicalize(&self.repo_root).ok();
            if candidate.is_some()
                && store.list_repos(None)?.iter().any(|other| {
                    other.instance_id == self.instance_id
                        && other
                            .local_root()
                            .and_then(|root| std::fs::canonicalize(root).ok())
                            == candidate
                })
            {
                anyhow::bail!(
                    "watcher checkout is already registered under another repository identity"
                );
            }
            anyhow::ensure!(self.repo_root.is_dir(), "watcher checkout is missing");
            let identity = if self.repo_root.join(".git").exists() {
                crate::ensure_own_git_metadata(&self.repo_root)?;
                crate::repo_head::checkout_origin_identity(
                    &self.repo_root,
                    &self.repo_root.to_string_lossy(),
                )
                .ok_or_else(|| anyhow::anyhow!("cannot verify watcher origin identity"))?
            } else {
                format!("file://{}", self.repo_root.display())
            };
            anyhow::ensure!(
                nestweaver_schema::repo_uid(&self.instance_id, &identity) == r_uid,
                "watcher checkout identity changed before its first publication"
            );
            return Ok(None);
        };
        crate::bare_clone::ensure_repo_root_matches_identity(store, r_uid, &self.repo_root)?;
        let same_root = repo
            .local_root()
            .and_then(|root| std::fs::canonicalize(root).ok())
            .zip(std::fs::canonicalize(&self.repo_root).ok())
            .is_some_and(|(stored, candidate)| stored == candidate);
        if !same_root {
            repo.root_path = Some(self.repo_root.to_string_lossy().into_owned());
        }
        let verdict = crate::repo_head::registered_root_in_store(store, &repo);
        if matches!(verdict, crate::repo_head::RegisteredRoot::Local { .. }) {
            return Ok(Some(verdict));
        }
        anyhow::bail!(
            "watcher cannot verify the registered checkout; restore or verify the original checkout before updating the index"
        );
    }

    /// Returns a handle that can request graceful shutdown from another
    /// thread.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle::from_flag(self.stop_flag.clone())
    }

    /// Block until shutdown is requested or the underlying debouncer
    /// errors. Returns `Ok(())` on graceful shutdown.
    ///
    /// Opens its own `GraphStore` from `self.db_path`. For sharing a store
    /// with the web server, use `run_with_store` instead.
    pub fn run(self) -> Result<(), anyhow::Error> {
        // nw-C1: this watcher is a writer, so it reconciles an abandoned
        // publication left by a crashed indexer instead of inheriting the wedge.
        let authority =
            nestweaver_store::acquire_db_write_lease(&self.db_path).map_err(|error| {
                anyhow::anyhow!("cannot start code watcher without writer authority: {error:?}")
            })?;
        let store = Arc::new(crate::index::open_store_for_writing_with_authority(
            &self.db_path,
            &authority,
        )?);
        self.run_inner(store, None)
    }

    /// Run under an exact writer authority already held by the caller for the
    /// watcher's complete lifetime.
    pub fn run_with_write_lease(
        self,
        authority: &nestweaver_store::DbWriteLease,
    ) -> Result<(), anyhow::Error> {
        let store = Arc::new(crate::index::open_store_for_writing_with_authority(
            &self.db_path,
            authority,
        )?);
        self.run_inner(store, None)
    }

    /// Like `run`, but uses a caller-provided `Arc<GraphStore>` and invokes
    /// `on_change` after every batch that mutates the graph. The callback
    /// also fires after the graph-generation counter is bumped so the web
    /// server can emit an SSE event to connected clients.
    pub fn run_with_store(
        self,
        store: Arc<GraphStore>,
        on_change: Option<Box<dyn Fn() + Send>>,
    ) -> Result<(), anyhow::Error> {
        self.run_inner(store, on_change)
    }

    fn start_cross_repo_relinker(&mut self, store: &Arc<GraphStore>) -> Option<RelinkerThread> {
        let timing = self.cross_repo_relink?;
        let db_path = store.db_path()?.to_path_buf();
        let lease = match &self.mutation_lease_factory {
            Some(factory) => Arc::clone(factory),
            None => {
                let gate = crate::write_gate::WriteGate::new();
                let factory: WatchMutationLeaseFactory = Arc::new(move |what: &'static str| {
                    Ok(Box::new(gate.blocking_lock(what)) as Box<dyn WatchMutationLease>)
                });
                self.mutation_lease_factory = Some(Arc::clone(&factory));
                factory
            }
        };
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let store = Arc::clone(store);
        let limits = self.limits;
        let thread = std::thread::Builder::new()
            .name("cross-repo-relinker".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::warn!(%error, "cross-repo relinker: cannot start a runtime");
                        return;
                    }
                };
                runtime.block_on(crate::cross_repo_links::run_cross_repo_link_relinker(
                    store,
                    db_path,
                    limits,
                    lease,
                    shutdown_rx,
                    timing,
                ));
            })
            .map_err(|error| tracing::warn!(%error, "cross-repo relinker: cannot spawn"))
            .ok()?;
        Some(RelinkerThread {
            shutdown: shutdown_tx,
            thread: Some(thread),
        })
    }

    /// Shared implementation used by both `run` and `run_with_store`.
    fn run_inner(
        mut self,
        store: Arc<GraphStore>,
        on_change: Option<Box<dyn Fn() + Send>>,
    ) -> Result<(), anyhow::Error> {
        // Stopped and joined when this function returns, however it returns.
        let _relinker = self.start_cross_repo_relinker(&store);
        // Register before inspecting or cold-indexing the tree. Events that
        // race the initial snapshot are queued by the debouncer and replayed
        // below, closing the former scan-then-watch lost-event window.
        let (tx, rx) = std::sync::mpsc::channel::<RawWatchResult>();
        let requeue = tx.clone();
        let mut watcher =
            notify::recommended_watcher(move |result: Result<Event, notify::Error>| match result {
                Ok(event) if event_should_be_queued(&event) => {
                    let _ = tx.send(Ok(event.paths));
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = tx.send(Err(error));
                }
            })
            .context("init code filesystem watcher")?;
        // A linked worktree's `.git` is a file. Commits write HEAD and refs in
        // the git dir and common dir, which sit outside the checkout, so the
        // root watch never sees a source-free commit.
        let external_git_dirs = external_git_metadata_dirs(&self.repo_root);
        watch_external_git_metadata(&mut watcher, &external_git_dirs);
        let git_exclude = self
            .repo_root
            .join(".git")
            .exists()
            .then(|| {
                crate::git_cmd::registered_checkout_git_path(&self.repo_root, "info/exclude").ok()
            })
            .flatten();
        // nw-651 on Linux: an unreadable subdirectory must not stop the whole
        // subscription; it is skipped and disclosed instead (`watch_tree`).
        #[cfg(test)]
        let tree = if self.emulate_inotify_watch {
            TreeWatch::start_emulating_inotify(watcher, &self.repo_root)
        } else {
            TreeWatch::start(watcher, &self.repo_root)
        };
        #[cfg(not(test))]
        let tree = TreeWatch::start(watcher, &self.repo_root);
        let mut tree = tree.with_context(|| format!("watch {}", self.repo_root.display()))?;
        // notify 9 reports directories it could not watch to the handler
        // while `watch` runs; disclose them like the failed-watch fallback did.
        tree.absorb_startup_errors(&rx, &requeue);
        drop(requeue);
        #[cfg(test)]
        if let Some(ready) = &self.ready_signal {
            let _ = ready.send(());
        }

        // Identity decision (see `resolve_watch_identity`): adopt an existing
        // `file://` graph rather than re-identifying+pruning, so a watch-first
        // start over a legacy DB never empties the graph.
        let (repo_url, r_uid) = resolve_watch_identity(&store, &self.instance_id, &self.repo_root)?;
        // Always, so a previous run's rows for directories that are now
        // watchable are cleared (no write when nothing changed).
        self.sync_unwatched_dirs(&repo_url, tree.unwatchable(), true);
        let mut subscribed_unwatchable = tree.unwatchable().to_vec();
        let mut pending = None;

        // A contract plan is a whole-repo view and must never point at
        // unchanged controllers that a minimal watch-first graph omitted.
        // Cold watchers therefore publish an authoritative initial source +
        // contract snapshot through the exact same atomic batch seam.
        let cold = store.lookup_repo(&r_uid)?.is_none();
        if cold {
            loop {
                let reader = self.reader_for(&repo_url)?;
                let initial_paths: Vec<PathBuf> = reader
                    .list_files()
                    .context("list files for initial watcher snapshot")?
                    .into_iter()
                    .map(|path| self.repo_root.join(path))
                    .filter(|path| is_watcher_input(path))
                    .collect();
                let outcome = match self.process_batch_and_notify(
                    &store,
                    &r_uid,
                    &repo_url,
                    &initial_paths,
                    &crate::index::FileSystemIndexEpilogueIo,
                    on_change.as_deref().map(|callback| callback as &dyn Fn()),
                ) {
                    Err(error) if error.is::<WatchMutationRefused>() => {
                        tracing::info!("CodeWatcher startup refused during shutdown; exiting");
                        return Ok(());
                    }
                    outcome => outcome?,
                };
                match outcome {
                    WatchBatchOutcome::Published { .. }
                    | WatchBatchOutcome::Unchanged
                    | WatchBatchOutcome::ManifestPending => break,
                    WatchBatchOutcome::PublishedPending { reason, .. } => {
                        tracing::warn!(error = %reason, "initial watcher snapshot committed; evidence repair remains owed");
                        pending = Some(crate::watcher::PendingReconciliation {
                            paths: None,
                            also_replay: Vec::new(),
                            failures: 0,
                            next_attempt: Instant::now(),
                        });
                        break;
                    }
                    WatchBatchOutcome::Skipped { reason }
                        if reason.downcast_ref::<WatchBatchStopped>().is_some() =>
                    {
                        tracing::info!(
                            "CodeWatcher stop requested during the initial snapshot; exiting"
                        );
                        return Ok(());
                    }
                    WatchBatchOutcome::Skipped { reason } => {
                        // A save racing the cold snapshot is expected to be
                        // queued because notification was registered first.
                        // Wait through one debounce window, discard those
                        // paths, and rebuild the authoritative whole-repo
                        // snapshot. If no event arrives, this is a stable bad
                        // input rather than a race and startup fails clearly.
                        match rx.recv_timeout(Duration::from_millis(2250)) {
                            Ok(Ok(_)) => {
                                let (_, queued_errors) = drain_queued_events(&rx);
                                tree.absorb_errors(&queued_errors);
                                continue;
                            }
                            Ok(Err(error)) => {
                                // A directory notify could not watch is not a
                                // failed snapshot; record it and retry.
                                tree.absorb_errors(&[error]);
                                continue;
                            }
                            Err(_) => {
                                return Err(reason.context(
                                    "cannot start code watcher without an authoritative initial graph",
                                ));
                            }
                        }
                    }
                }
            }
        }

        // nw-664: replay what changed while no watcher was listening. A cold
        // repo was just snapshotted whole, so only an indexed one needs a drift
        // scan here. Any committed cold evidence repair stays pending for the
        // same retry loop below, even when no further source event arrives.
        // The notify subscription is already live, so a save racing this
        // scan is queued and replayed by the loop; overlap is harmless. Runs
        // before readiness so "ready" normally means the graph matches disk.
        // A failure does not stop live watching (a restart would only meet
        // the same failure): it is disclosed and retried below with backoff.
        let mut startup_delegated =
            !cold && self.delegate_reindex(&store, &r_uid, 0, false, true, false);
        if !cold && !startup_delegated {
            if self.stop_flag.load(Ordering::Acquire) {
                return Ok(());
            }
            pending = match self.attempt_reconciliation(
                &store,
                &r_uid,
                &repo_url,
                on_change.as_deref().map(|callback| callback as &dyn Fn()),
                0,
            ) {
                Ok(pending) => pending,
                Err(error) => {
                    tracing::info!(
                        "CodeWatcher startup reconciliation refused during shutdown; exiting: {error:#}"
                    );
                    return Ok(());
                }
            };
        }
        // A stopped-window scan may transfer real drift after the initial
        // HEAD-only admission. Do not try to certify HEAD while queued work
        // still owns reconciliation.
        if !cold && !startup_delegated && pending.is_none() {
            startup_delegated = self.delegate_reindex(&store, &r_uid, 0, false, false, false);
        }
        // A commit that landed while nothing was watching never produces a
        // live event. Once startup has applied the tree, record that HEAD
        // under the same clean-tree rule as a live ref update.
        if !startup_delegated
            && pending.is_none()
            && self.record_applied_head_quietly(&store, &r_uid, false, "at startup")?
        {
            return Ok(());
        }
        if let Some(ready) = self.ready_callback.take() {
            ready();
        }
        tracing::info!(
            repo = %self.repo_root.display(),
            db = %self.db_path.display(),
            "CodeWatcher running"
        );

        let (mut replay_batch, queued_errors) = drain_queued_events(&rx);
        tree.absorb_errors(&queued_errors);
        if tree.unwatchable() != subscribed_unwatchable.as_slice() {
            subscribed_unwatchable = tree.unwatchable().to_vec();
            self.sync_unwatched_dirs(&repo_url, &subscribed_unwatchable, false);
        }

        loop {
            if self.stop_flag.load(Ordering::Relaxed) {
                tracing::info!("CodeWatcher stop requested; exiting");
                return Ok(());
            }
            // nw-664: retry an owed startup reconciliation once its backoff
            // elapses — on the receive-timeout tick when idle, between
            // batches when busy.
            if pending
                .as_ref()
                .is_some_and(|owed| Instant::now() >= owed.next_attempt)
                && !self.delegate_reindex(&store, &r_uid, 0, false, false, false)
                && let Some(owed) = pending.take()
            {
                match self.attempt_reconciliation(
                    &store,
                    &r_uid,
                    &repo_url,
                    on_change.as_deref().map(|callback| callback as &dyn Fn()),
                    owed.failures,
                ) {
                    Ok(next) => {
                        let landed = next.is_none();
                        pending = next;
                        if landed
                            && !self.delegate_reindex(&store, &r_uid, 0, false, false, false)
                            && self.record_applied_head_quietly(
                                &store,
                                &r_uid,
                                false,
                                "after reconciliation",
                            )?
                        {
                            return Ok(());
                        }
                    }
                    Err(_) => return Ok(()),
                }
            }

            let mut watch_errors = Vec::new();
            let mut batch = if !replay_batch.is_empty() {
                std::mem::take(&mut replay_batch)
            } else {
                match receive_debounced_paths(
                    &rx,
                    self.debounce,
                    &self.stop_flag,
                    &mut watch_errors,
                ) {
                    WatchReceive::Batch(paths) => paths,
                    WatchReceive::NotifyError(err) => {
                        if !self.repo_root.exists() {
                            tracing::error!(
                                repo = %self.repo_root.display(),
                                "repo root no longer exists; watcher exiting"
                            );
                            return Err(anyhow::anyhow!(
                                "repo root '{}' was deleted or unmounted",
                                self.repo_root.display()
                            ));
                        }
                        tree.absorb_errors(&[err]);
                        if tree.unwatchable() != subscribed_unwatchable.as_slice() {
                            subscribed_unwatchable = tree.unwatchable().to_vec();
                            self.sync_unwatched_dirs(&repo_url, &subscribed_unwatchable, false);
                        }
                        continue;
                    }
                    WatchReceive::Timeout => {
                        if !self.repo_root.exists() {
                            tracing::error!(
                                repo = %self.repo_root.display(),
                                "repo root vanished during watch; exiting"
                            );
                            return Err(anyhow::anyhow!(
                                "repo root '{}' was deleted or unmounted",
                                self.repo_root.display()
                            ));
                        }
                        tree.retry_unwatchable_on_idle(Instant::now(), &self.stop_flag)
                    }
                    WatchReceive::Disconnected => {
                        tracing::warn!("code debouncer disconnected; exiting");
                        return Ok(());
                    }
                    WatchReceive::Stop => {
                        tracing::info!("CodeWatcher stop requested; exiting");
                        return Ok(());
                    }
                }
            };

            // nw-651 on Linux: a directory created under a non-recursively
            // watched one needs its own watch, and its files may predate it.
            tree.absorb_errors(&watch_errors);
            let adopted = tree.adopt_new_dirs(&batch);
            batch.extend(adopted);
            if tree.unwatchable() != subscribed_unwatchable.as_slice() {
                subscribed_unwatchable = tree.unwatchable().to_vec();
                self.sync_unwatched_dirs(&repo_url, &subscribed_unwatchable, false);
            }
            if batch.is_empty() {
                continue;
            }
            // nw-808: `.git` is not source. A commit that changes no indexable
            // file only updates HEAD and refs, so it must still be able to
            // record `indexed_sha` without a source batch.
            let head_moved = batch
                .iter()
                .any(|path| git_head_or_refs_event(&self.repo_root, &external_git_dirs, path));
            // `.git/info/exclude` is git metadata AND an ignore file: an edit
            // re-evaluates which sources the walk hides.
            let source_events: Vec<PathBuf> = batch
                .iter()
                .filter_map(|path| {
                    if git_exclude.as_ref().is_some_and(|exclude| {
                        path == exclude || exclude.parent() == Some(path.as_path())
                    }) || path
                        .strip_prefix(&self.repo_root)
                        .is_ok_and(|rel| rel == Path::new(".git/info/exclude"))
                    {
                        // External metadata paths cannot be walked as source.
                        // Replay the existing whole-checkout ignore scope.
                        Some(self.repo_root.join(".git/info/exclude"))
                    } else if !is_dot_git_metadata(&self.repo_root, &external_git_dirs, path) {
                        Some(path.clone())
                    } else {
                        None
                    }
                })
                .collect();
            let possible_source_change = self.background_reindex.is_some()
                && source_events
                    .iter()
                    .any(|path| !is_graph_artifact(&self.db_path, path));
            if (possible_source_change || head_moved)
                && self.delegate_reindex(
                    &store,
                    &r_uid,
                    source_events
                        .iter()
                        .filter(|path| is_watcher_input(path))
                        .count(),
                    possible_source_change,
                    head_moved,
                    false,
                )
            {
                continue;
            }
            if source_events.is_empty() {
                if head_moved
                    && self.record_applied_head_quietly(
                        &store,
                        &r_uid,
                        pending.is_some(),
                        "after HEAD moved",
                    )?
                {
                    return Ok(());
                }
                continue;
            }
            let start = Instant::now();
            let outcome = match self.process_batch_and_notify(
                &store,
                &r_uid,
                &repo_url,
                &source_events,
                &crate::index::FileSystemIndexEpilogueIo,
                on_change.as_deref().map(|callback| callback as &dyn Fn()),
            ) {
                Err(error) if error.downcast_ref::<WatchMutationRefused>().is_some() => {
                    tracing::info!("CodeWatcher batch refused during shutdown; exiting");
                    return Ok(());
                }
                result => result?,
            };
            let files_processed = match outcome {
                WatchBatchOutcome::Published { files_processed } => {
                    self.report_batch(None);
                    // nw-664 review: these paths are now what the graph holds,
                    // so any disclosure about them is stale.
                    // An unwatched directory's row stays: a batch touching
                    // it (or an ancestor) says nothing about its watch.
                    let settled: Vec<PathBuf> = source_events
                        .iter()
                        .filter(|path| {
                            !self
                                .unwatched_dirs
                                .iter()
                                .any(|(dir, _)| dir.starts_with(path))
                        })
                        .cloned()
                        .collect();
                    crate::index_md::clear_code_reconciliation_paths(
                        &self.db_path,
                        &self.repo_root,
                        &settled,
                    );
                    files_processed
                }
                WatchBatchOutcome::Unchanged | WatchBatchOutcome::ManifestPending => {
                    if head_moved
                        && self.record_applied_head_quietly(
                            &store,
                            &r_uid,
                            pending.is_some(),
                            "after HEAD moved",
                        )?
                    {
                        return Ok(());
                    }
                    continue;
                }
                WatchBatchOutcome::PublishedPending {
                    files_processed,
                    reason,
                } => {
                    tracing::warn!(error = %reason, files_processed, "code watcher committed; evidence repair remains owed");
                    self.report_batch(None);
                    self.record_debt(&source_events, &[], Some(&format!("{reason:#}")));
                    if pending.is_none() {
                        pending = Some(crate::watcher::PendingReconciliation {
                            paths: None,
                            also_replay: Vec::new(),
                            failures: 0,
                            next_attempt: Instant::now(),
                        });
                    }
                    files_processed
                }
                WatchBatchOutcome::Skipped { reason }
                    if reason.downcast_ref::<WatchBatchStopped>().is_some() =>
                {
                    // Nothing was published; startup reconciliation replays
                    // these paths on the next run.
                    tracing::info!("CodeWatcher stop requested mid-batch; exiting: {reason}");
                    return Ok(());
                }
                WatchBatchOutcome::Skipped { reason } => {
                    // nw-669: this used to be the whole handling — a warning,
                    // then the batch was gone. Nothing retried it and nothing
                    // disclosed it, so with one unreadable contract-language
                    // source in the repo every live edit was silently lost.
                    // Hand it to the startup reconciliation's retry instead:
                    // an attempt recomputes disk-vs-graph drift (which holds
                    // these paths, since the graph never took them), replays
                    // it, and on failure discloses it as owed and retries on
                    // the shared backoff until it lands.
                    tracing::warn!(
                        error = %reason,
                        "code watcher batch skipped before publication; previous graph \
                         preserved; reconciling with retry"
                    );
                    self.report_batch(Some(&format!("{reason:#}")));
                    // A later walk may be empty after the last source vanished.
                    if self.repo_root.join(".git").exists()
                        || store
                            .get_repo_directory_provenance(&r_uid)
                            .is_ok_and(|proof| proof.is_some())
                    {
                        self.remember_skipped_paths(&source_events);
                    }
                    // nw-669 review: only when no retry is owed yet. An owed
                    // retry keeps its schedule — its recomputed drift will
                    // include these paths — so in a permanently blocked repo
                    // an autosave costs one failing live batch, not also a
                    // full walk and a failing replay every time.
                    if pending.is_none() {
                        pending = Some(crate::watcher::PendingReconciliation {
                            paths: None,
                            also_replay: Vec::new(),
                            failures: 0,
                            next_attempt: Instant::now(),
                        });
                    }
                    if head_moved
                        && self.record_applied_head_quietly(
                            &store,
                            &r_uid,
                            true,
                            "after HEAD moved",
                        )?
                    {
                        return Ok(());
                    }
                    continue;
                }
            };
            if head_moved
                && self.record_applied_head_quietly(
                    &store,
                    &r_uid,
                    pending.is_some(),
                    "after HEAD moved",
                )?
            {
                return Ok(());
            }
            let duration = start.elapsed();
            tracing::info!(
                files_processed,
                elapsed_secs = format!("{:.1}", duration.as_secs_f64()),
                "Re-indexed {} file(s) ({:.1}s)",
                files_processed,
                duration.as_secs_f64()
            );

            // Notification is coupled to the published outcome by
            // `process_batch_and_notify`; skipped/dirty batches cannot emit a
            // false-positive SSE change event.
        }
    }

    /// Expand only affected subtrees. Missing directories require the indexed
    /// inventory: filesystem metadata alone cannot recover their descendants.
    /// Keep indexed paths even when policy now excludes them so publication
    /// retracts stale coverage instead of silently leaving it behind.
    ///
    /// Linear in the batch: a mass edit or delete under an ignored or skipped
    /// directory (20,000 files) used to cost one quadratic root dedupe, one
    /// probe of every graphed file against every root, and one batch row per
    /// vanished path, all under the write lease. A path the walk hides is only
    /// kept when the graph holds it (to be retracted), a vanished path only
    /// when the graph holds it (to be deleted), and a stop request abandons
    /// the batch before publication.
    #[cfg(test)]
    fn expand_event_paths(
        &self,
        store: &GraphStore,
        r_uid: &str,
        reader: &crate::content_reader::FilesystemReader,
        repo_url: &str,
        events: &[PathBuf],
    ) -> anyhow::Result<Vec<PathBuf>> {
        let paths = self.event_snapshot_paths(store, r_uid, events)?;
        let (initial, probes) = self.batch_input_snapshot_with_probes(reader, &paths)?;
        self.expand_event_paths_with_snapshot(
            store, r_uid, reader, repo_url, events, &initial, &probes, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_event_paths_with_snapshot(
        &self,
        store: &GraphStore,
        r_uid: &str,
        reader: &crate::content_reader::FilesystemReader,
        repo_url: &str,
        events: &[PathBuf],
        initial: &BatchInputSnapshot,
        probes: &HashSet<PathBuf>,
        reconcile_resolver_config: bool,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let mut paths = HashSet::new();
        let mut incumbent_paths = HashSet::new();
        let mut subtrees = Vec::new();
        // Existing event files: admitted below unless the walk hides them.
        let mut event_files = Vec::new();
        // Directories whose ignore rules changed: re-evaluated for visibility.
        let mut ignore_roots = Vec::new();
        // A consumed config is authoritative regardless of its filename suffix.
        // Reuse the initial snapshot's discovery and signatures: no extra walk,
        // cached facts or context pass is introduced for source-only batches.
        if reconcile_resolver_config
            || events.iter().any(|event| {
                event.strip_prefix(&self.repo_root).is_ok_and(|relative| {
                    preparation_relative_path(relative).is_some()
                        && probes.iter().any(|probe| probe.starts_with(event))
                })
            })
        {
            for path in initial
                .signatures
                .keys()
                .filter(|path| is_watcher_input(path))
            {
                paths.insert(path.clone());
                // Includes vanished/excluded graph incumbents explicitly
                // captured before expansion, not just visible current files.
                incumbent_paths.insert(path.clone());
            }
        }
        for (seen, path) in events
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .enumerate()
        {
            if seen % 1024 == 0 {
                self.ensure_not_stopping()?;
            }
            let Ok(rel) = path.strip_prefix(&self.repo_root) else {
                continue;
            };
            if rel
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                continue;
            }
            if let Some(scope) = ignore_rules_scope(rel) {
                ignore_roots.push(self.repo_root.join(scope));
            }
            let metadata = std::fs::symlink_metadata(path);
            match metadata {
                Ok(meta) if meta.is_dir() => subtrees.push(path.clone()),
                Ok(meta) if meta.is_file() => {
                    subtrees.push(path.clone());
                    // Policy-excluded files are dropped below unless the
                    // graph holds them; only the rest need the walk.
                    if is_watcher_input(path) && reader.accepts_path(rel) {
                        event_files.push(rel.to_path_buf());
                    }
                }
                Ok(meta) if meta.file_type().is_symlink() => subtrees.push(path.clone()),
                // A vanished path is a deletion candidate only if the graph
                // holds it, which the inventory pass below decides.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    subtrees.push(path.clone());
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("inspect watcher event {}", path.display()));
                }
                _ => {}
            }
        }
        // Collapse overlapping directory notifications before walking. A
        // directory and its file notifications still publish each file once.
        // `Path` orders by component, so every descendant of a root sorts
        // directly after it: comparing with the last root kept is enough.
        subtrees.sort();
        subtrees.dedup();
        let mut roots: Vec<PathBuf> = Vec::new();
        for subtree in subtrees {
            if !roots.last().is_some_and(|root| subtree.starts_with(root)) {
                roots.push(subtree);
            }
        }
        let root_set: HashSet<&Path> = roots.iter().map(PathBuf::as_path).collect();
        let under_root = |path: &Path| {
            #[cfg(test)]
            expansion_witness::probe();
            path.ancestors().any(|ancestor| root_set.contains(ancestor))
        };
        if !roots.is_empty() {
            for (_, rel) in store.list_files_by_repo(r_uid)? {
                let path = self.repo_root.join(&rel);
                if is_watcher_input(&path) && under_root(&path) {
                    incumbent_paths.insert(path.clone());
                    paths.insert(path);
                }
            }
        }
        // Specs need not have File nodes, but their declared contracts retain
        // the input path needed to retract a removed spec-only directory.
        if !roots.is_empty() {
            for contract in store.list_contracts(Some(r_uid))? {
                let path = self.repo_root.join(contract.source_path);
                if is_watcher_input(&path) && under_root(&path) {
                    incumbent_paths.insert(path.clone());
                    paths.insert(path);
                }
            }
        }
        self.ensure_not_stopping()?;
        // One restricted walk decides every event file: what it hides (an
        // ignored directory is never entered) has nothing to publish unless
        // the graph holds it, and those are already incumbents.
        let hidden =
            sources_hidden_from_walk(&self.repo_root, event_files.iter().map(PathBuf::as_path));
        for rel in event_files {
            if !hidden.contains(&rel) {
                paths.insert(self.repo_root.join(rel));
            }
        }
        let mut policy = None;
        for root in roots {
            let relative = root.strip_prefix(&self.repo_root)?;
            if path_has_symlink(&self.repo_root, relative)? || !reader.accepts_path(relative) {
                continue;
            }
            match std::fs::read_dir(&root) {
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("enumerate watched subtree {}", root.display()));
                }
            }
            if policy.is_none() {
                policy = Some(Arc::new(self.reader_for(repo_url)?));
            }
            #[cfg(test)]
            expansion_witness::walk();
            let policy = Arc::clone(policy.as_ref().expect("set above"));
            let repo_root = self.repo_root.clone();
            for entry in ignore::WalkBuilder::new(&root)
                // Global excludes are anchored at the worktree top, as git does.
                .current_dir(&self.repo_root)
                .follow_links(false)
                .hidden(false)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .filter_entry(move |entry| {
                    entry
                        .path()
                        .strip_prefix(&repo_root)
                        .is_ok_and(|rel| policy.accepts_path(rel))
                })
                .build()
            {
                self.ensure_not_stopping()?;
                let entry = entry.context("enumerate watched subtree")?;
                if entry.file_type().is_some_and(|kind| kind.is_file())
                    && is_watcher_input(entry.path())
                    && reader.accepts_path(entry.path().strip_prefix(&self.repo_root)?)
                {
                    paths.insert(entry.into_path());
                }
            }
        }
        if !ignore_roots.is_empty() {
            let policy = match &policy {
                Some(policy) => Arc::clone(policy),
                None => Arc::new(self.reader_for(repo_url)?),
            };
            for path in self.ignore_rule_changes(store, r_uid, reader, policy, ignore_roots)? {
                incumbent_paths.insert(path.clone());
                paths.insert(path);
            }
        }
        paths.retain(|path| {
            incumbent_paths.contains(path)
                || path
                    .strip_prefix(&self.repo_root)
                    .is_ok_and(|rel| reader.accepts_path(rel))
        });
        let mut paths: Vec<_> = paths.into_iter().collect();
        paths.sort();
        Ok(paths)
    }

    /// The sources whose visibility an ignore-rule edit changed under
    /// `roots`: graphed sources the walk now hides (or that policy excludes,
    /// or that vanished), to retract, and visible sources the graph lacks, to
    /// add. A source both visible and graphed is unaffected by the edit and is
    /// not re-parsed, so editing a root `.gitignore` does not re-index the
    /// repository. A graphed source under a directory the walk cannot read is
    /// left alone, as the startup reconciliation leaves it.
    fn ignore_rule_changes(
        &self,
        store: &GraphStore,
        r_uid: &str,
        reader: &crate::content_reader::FilesystemReader,
        policy: Arc<crate::content_reader::FilesystemReader>,
        mut roots: Vec<PathBuf>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        roots.sort();
        roots.dedup();
        let mut collapsed: Vec<PathBuf> = Vec::new();
        for root in roots {
            if !collapsed.last().is_some_and(|kept| root.starts_with(kept)) {
                collapsed.push(root);
            }
        }
        let root_set: HashSet<&Path> = collapsed.iter().map(PathBuf::as_path).collect();
        let graphed: HashSet<PathBuf> = store
            .list_files_by_repo(r_uid)?
            .into_iter()
            .map(|(_, rel)| self.repo_root.join(rel))
            .filter(|path| {
                is_watcher_input(path)
                    && path.ancestors().any(|ancestor| root_set.contains(ancestor))
            })
            .collect();
        let mut visible = HashSet::new();
        for root in &collapsed {
            if !root.is_dir() {
                continue;
            }
            let walk_policy = Arc::clone(&policy);
            let repo_root = self.repo_root.clone();
            for entry in ignore::WalkBuilder::new(root)
                .current_dir(&self.repo_root)
                .follow_links(false)
                .hidden(false)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .filter_entry(move |entry| {
                    entry
                        .path()
                        .strip_prefix(&repo_root)
                        .is_ok_and(|rel| walk_policy.accepts_path(rel))
                })
                .build()
            {
                self.ensure_not_stopping()?;
                let Ok(entry) = entry else {
                    continue;
                };
                if entry.file_type().is_some_and(|kind| kind.is_file())
                    && is_watcher_input(entry.path())
                    && reader.accepts_path(entry.path().strip_prefix(&self.repo_root)?)
                {
                    visible.insert(entry.into_path());
                }
            }
        }
        // A visible source the graph lacks may be one the index skipped
        // (binary, oversized, unreadable): only a readable one is admitted, or
        // the batch would fail on it at every ignore-file edit.
        let mut changed: Vec<PathBuf> = visible
            .difference(&graphed)
            .filter(|path| {
                path.strip_prefix(&self.repo_root)
                    .is_ok_and(|rel| reader.read_file(rel).is_ok())
            })
            .cloned()
            .collect();
        let mut present = Vec::new();
        for path in graphed.difference(&visible) {
            match std::fs::symlink_metadata(path) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    changed.push(path.clone());
                }
                Ok(_) => present.push(path.strip_prefix(&self.repo_root)?.to_path_buf()),
                Err(_) => {}
            }
        }
        let hidden =
            sources_hidden_from_walk(&self.repo_root, present.iter().map(PathBuf::as_path));
        for rel in present {
            let path = self.repo_root.join(&rel);
            if hidden.contains(&rel)
                || matches!(
                    source_policy_exclusion(reader, &self.repo_root, &path),
                    Ok(Some(_))
                )
            {
                changed.push(path);
            }
        }
        Ok(changed)
    }

    /// Fail a batch that has not published yet once shutdown is requested, so
    /// a long batch cannot hold the write lease past the daemon's drain.
    fn ensure_not_stopping(&self) -> anyhow::Result<()> {
        if self.stop_flag.load(Ordering::Acquire) {
            anyhow::bail!(WatchBatchStopped);
        }
        Ok(())
    }

    /// Prepare and atomically publish one watcher batch.
    ///
    /// All whole-repo contract reads and parsing finish before publication is
    /// established. Source replacement, reverse-dependent resolution, and
    /// contract replacement then share one transaction. Any failure before
    /// commit preserves the previously committed graph; because finalization
    /// is deliberately skipped, `.index-dirty` remains as the durable
    /// fail-closed signal and callers cannot report success.
    #[cfg(test)]
    fn process_batch_with_io(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        relevant: &[PathBuf],
        epilogue_io: &dyn crate::index::IndexEpilogueIo,
    ) -> Result<WatchBatchOutcome, anyhow::Error> {
        self.process_batch_with_io_and_hook(store, r_uid, repo_url, relevant, epilogue_io, || {})
    }

    #[cfg(test)]
    fn process_batch_with_io_and_hook<F>(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        relevant: &[PathBuf],
        epilogue_io: &dyn crate::index::IndexEpilogueIo,
        after_plan: F,
    ) -> Result<WatchBatchOutcome, anyhow::Error>
    where
        F: FnOnce(),
    {
        self.process_batch_with_plan(
            store,
            r_uid,
            repo_url,
            relevant,
            epilogue_io,
            None,
            true,
            true,
            after_plan,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    fn process_batch_with_plan<F>(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        relevant: &[PathBuf],
        epilogue_io: &dyn crate::index::IndexEpilogueIo,
        prepared_contracts: Option<&crate::index::ContractDerivationPlan>,
        publish_contracts: bool,
        validate_known_specs: bool,
        after_plan: F,
    ) -> Result<WatchBatchOutcome, anyhow::Error>
    where
        F: FnOnce(),
    {
        let mut mutation_lease = None;
        let outcome = self.process_batch_with_plan_and_admission(
            store,
            r_uid,
            repo_url,
            relevant,
            epilogue_io,
            prepared_contracts,
            publish_contracts,
            validate_known_specs,
            false,
            after_plan,
            || {
                mutation_lease = self.acquire_mutation_lease("watch_code_batch")?;
                Ok(true)
            },
        );
        drop(mutation_lease);
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn process_batch_with_plan_and_admission<F, G>(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        relevant: &[PathBuf],
        epilogue_io: &dyn crate::index::IndexEpilogueIo,
        prepared_contracts: Option<&crate::index::ContractDerivationPlan>,
        publish_contracts: bool,
        validate_known_specs: bool,
        reconcile_resolver_config: bool,
        after_plan: F,
        admit: G,
    ) -> Result<WatchBatchOutcome, anyhow::Error>
    where
        F: FnOnce(),
        G: FnOnce() -> anyhow::Result<bool>,
    {
        let prepare_started = Instant::now();
        let base = (store.graph_generation(), store.index_publication_revision());
        let event_paths = relevant.to_vec();
        let insert_initial_repo = store.lookup_repo(r_uid)?.is_none();
        let initial_directory_provenance = insert_initial_repo
            .then(|| crate::repo_head::directory_provenance(&self.repo_root, "watch"))
            .flatten();
        let reader = self.reader_for(repo_url)?;
        // Manifest edits do not require source parsing or symbol writes. Debt
        // must precede generation invalidation so interruption cannot leave a
        // valid-looking cache for old package inputs.
        let mut manifest_changed = false;
        let mut admitted_cargo = false;
        for path in relevant {
            let Ok(relative) = path.strip_prefix(&self.repo_root) else {
                continue;
            };
            if crate::manifest::is_manifest_input(relative)
                && reader.accepts_path(relative)
                && !path_has_symlink(&self.repo_root, relative)?
                && path_not_gitignored(&self.repo_root, relative)?
            {
                manifest_changed = true;
                admitted_cargo |= relative == Path::new("Cargo.toml");
            }
        }
        // Capture all existing and graphed source extents before expansion.
        // A deleted/excluded incumbent must have an explicit initial signature;
        // adding a missing signature after discovery would admit an ABA gap.
        let snapshot_paths = match self.event_snapshot_paths(store, r_uid, &event_paths) {
            Ok(paths) => paths,
            Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
        };
        let (source_snapshot, resolver_probes) =
            match self.batch_input_snapshot_with_probes(&reader, &snapshot_paths) {
                Ok(snapshot) => snapshot,
                Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
            };
        let code_events: Vec<_> = relevant
            .iter()
            .filter(|path| {
                path.strip_prefix(&self.repo_root).is_ok_and(|rel| {
                    (admitted_cargo
                        && rel == Path::new("Cargo.toml")
                        && resolver_probes.contains(*path))
                        || !crate::manifest::is_manifest_input(rel)
                        || is_supported_source(path)
                        || crate::contracts::is_spec_file(&path.to_string_lossy())
                })
            })
            .cloned()
            .collect();
        let relevant = match self.expand_event_paths_with_snapshot(
            store,
            r_uid,
            &reader,
            repo_url,
            &code_events,
            &source_snapshot,
            &resolver_probes,
            reconcile_resolver_config,
        ) {
            Ok(paths) => paths,
            Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
        };
        let preparation_reader = PreparationReader {
            inner: &reader,
            signatures: &source_snapshot,
            invalidated: AtomicBool::new(false),
        };
        if relevant.is_empty() && !insert_initial_repo && prepared_contracts.is_none() {
            if !manifest_changed {
                return Ok(WatchBatchOutcome::Unchanged);
            }
            if let Err(reason) = self.ensure_not_stopping() {
                return Ok(WatchBatchOutcome::Skipped { reason });
            }
            if !admit()? {
                return Ok(WatchBatchOutcome::Unchanged);
            }
            if let Err(reason) = self.validate_prepared_batch(
                store,
                &reader,
                base,
                &snapshot_paths,
                &source_snapshot,
            ) {
                return Ok(WatchBatchOutcome::Skipped { reason });
            }
            match self.publish_manifest_invalidation(store, r_uid) {
                Ok(true) => {}
                Ok(false) => {
                    return Ok(WatchBatchOutcome::Skipped {
                        reason: anyhow::anyhow!(
                            "publication busy; manifest watcher batch must retry"
                        ),
                    });
                }
                Err(reason) if reason.is::<WatchOwnershipRefused>() => {
                    return Ok(WatchBatchOutcome::Skipped { reason });
                }
                Err(reason) => return Err(reason),
            }
            return Ok(WatchBatchOutcome::ManifestPending);
        }
        // A partial walk cannot silently retract a known unreadable spec.
        let known_specs: HashSet<String> = if validate_known_specs {
            store
                .list_contracts(Some(r_uid))?
                .into_iter()
                .map(|contract| contract.source_path)
                .filter(|path| crate::contracts::is_spec_file(path))
                .collect()
        } else {
            HashSet::new()
        };
        for source_path in known_specs {
            #[cfg(test)]
            known_spec_guard_witness::record(&source_path, false);
            let relative = Path::new(&source_path);
            let eligible = (|| -> anyhow::Result<bool> {
                Ok(reader.accepts_path(relative)
                    && path_not_gitignored(&self.repo_root, relative)?
                    && !path_has_symlink(&self.repo_root, relative)?)
            })();
            match eligible {
                Ok(false) => continue,
                Ok(true) => {}
                Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
            }
            match std::fs::symlink_metadata(self.repo_root.join(relative)) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(reason) => {
                    return Ok(WatchBatchOutcome::Skipped {
                        reason: reason.into(),
                    });
                }
                Ok(metadata) => {
                    if metadata.len() > reader.max_source_file_bytes() {
                        continue;
                    }
                    #[cfg(test)]
                    known_spec_guard_witness::record(&source_path, true);
                    if let Err(reason) = preparation_reader.read_file(relative) {
                        if reason
                            .downcast_ref::<crate::content_reader::SourceTooLarge>()
                            .is_some()
                            || reason
                                .downcast_ref::<crate::content_reader::BinarySource>()
                                .is_some()
                        {
                            continue;
                        }
                        return Ok(WatchBatchOutcome::Skipped { reason });
                    }
                }
            }
        }
        let owned_contract_plan;
        let contract_plan = match prepared_contracts {
            Some(plan) => plan,
            None => {
                #[cfg(test)]
                if let Some(observer) = &self.contract_plan_observer {
                    observer();
                }
                owned_contract_plan = match crate::index::prepare_watcher_contract_derivation(
                    &preparation_reader,
                    r_uid,
                    repo_url,
                ) {
                    Ok(plan) => plan,
                    Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
                };
                &owned_contract_plan
            }
        };
        for (path, expected) in contract_plan
            .input_hashes
            .iter()
            .chain(&contract_plan.observed_input_hashes)
        {
            let actual = source_snapshot
                .get(&self.repo_root.join(path))
                .and_then(|signature| readable_signature(signature))
                .map(|(_, source, _)| source);
            if actual != Some(expected.as_str()) {
                return Ok(WatchBatchOutcome::Skipped {
                    reason: anyhow::anyhow!(
                        "contract plan differs from initial watcher input: {path}"
                    ),
                });
            }
        }
        for skipped in &contract_plan.skipped_files {
            tracing::warn!(
                path = %skipped.path,
                reason = ?skipped.reason_code,
                detail = %skipped.reason,
                "watcher published degraded coverage for a policy-skipped contract input"
            );
        }
        after_plan();
        let mut prepared_paths = Vec::new();
        let mut parse_skipped = HashSet::new();
        let mut changed: HashSet<String> = HashSet::new();
        let mut removed: HashSet<String> = HashSet::new();
        // Startup drift enumerates through the walk, which already drops
        // ignored paths. A single event does not, so a tracked source the walk
        // discloses as ignored must stay out here too.
        let hidden = sources_hidden_from_walk(
            &self.repo_root,
            relevant
                .iter()
                .filter(|path| is_supported_source(path) && path.is_file())
                .filter_map(|path| path.strip_prefix(&self.repo_root).ok()),
        );
        // An ignored file the graph never held has nothing to retract; queuing
        // a delete for it would still cost a full batch publication.
        let graphed: HashSet<String> = if hidden.is_empty() {
            HashSet::new()
        } else {
            store
                .list_files_by_repo(r_uid)?
                .into_iter()
                .map(|(_, path)| path)
                .collect()
        };
        for path in relevant.iter().filter(|path| is_supported_source(path)) {
            if let Err(reason) = self.ensure_not_stopping() {
                return Ok(WatchBatchOutcome::Skipped { reason });
            }
            let rel_path = match path.strip_prefix(&self.repo_root) {
                Ok(r) => r,
                Err(_) => {
                    tracing::debug!(
                        path = %path.display(),
                        "path outside repo root; skipping"
                    );
                    continue;
                }
            };
            let rel_str = rel_path.to_string_lossy().into_owned();
            let exclusion = match source_policy_exclusion(&reader, &self.repo_root, path)? {
                Some(reason) => Some(reason),
                None if hidden.contains(rel_path) => {
                    if !graphed.contains(&rel_str) {
                        continue;
                    }
                    Some("repository ignore rules")
                }
                None => None,
            };
            if let Some(reason) = exclusion {
                tracing::warn!(
                    path = %rel_path.display(), reason,
                    "watched source is policy-excluded; removing stale graph coverage"
                );
                removed.insert(rel_str.clone());
                prepared_paths.push(PreparedPath::Delete { rel_path: rel_str });
                continue;
            }
            match std::fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => {
                    let prepared = match prepare_code_file(
                        &preparation_reader,
                        rel_path,
                        r_uid,
                        repo_url,
                    ) {
                        Ok(prepared) => prepared,
                        Err(reason)
                            if reason
                                .downcast_ref::<crate::content_reader::SourceTooLarge>()
                                .is_some()
                                || reason.downcast_ref::<UnparsableSource>().is_some() =>
                        {
                            tracing::warn!(
                                path = %rel_path.display(),
                                %reason,
                                "watched source is policy-skipped; removing stale graph coverage"
                            );
                            if reason.is::<UnparsableSource>() {
                                parse_skipped.insert(rel_str.clone());
                            }
                            removed.insert(rel_str.clone());
                            prepared_paths.push(PreparedPath::Delete { rel_path: rel_str });
                            continue;
                        }
                        Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
                    };
                    if contract_plan
                        .input_hashes
                        .get(&rel_str)
                        .is_some_and(|expected| expected != &prepared.file.content_hash)
                    {
                        return Ok(WatchBatchOutcome::Skipped {
                            reason: anyhow::anyhow!(
                                "watched controller changed while contract batch was being prepared: {rel_str}"
                            ),
                        });
                    }
                    changed.insert(rel_str);
                    prepared_paths.push(PreparedPath::Replace(Box::new(prepared)));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    removed.insert(rel_str.clone());
                    prepared_paths.push(PreparedPath::Delete { rel_path: rel_str });
                }
                Ok(_) => {
                    removed.insert(rel_str.clone());
                    prepared_paths.push(PreparedPath::Delete { rel_path: rel_str });
                }
                Err(error) => {
                    return Ok(WatchBatchOutcome::Skipped {
                        reason: anyhow::Error::new(error)
                            .context(format!("inspect watched path {}", path.display())),
                    });
                }
            }
        }

        let final_contract_snapshot =
            match crate::index::watcher_contract_input_snapshot(&preparation_reader) {
                Ok(snapshot) => snapshot,
                Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
            };
        if final_contract_snapshot != contract_plan.observed_input_hashes {
            return Ok(WatchBatchOutcome::Skipped {
                reason: anyhow::anyhow!(
                    "contract inputs changed after watcher plan while changed paths were frozen"
                ),
            });
        }

        // nw-008 Phase 0 — transitive reverse-dependents from the LIVE graph,
        // BEFORE any mutation (the per-file `DETACH DELETE` destroys the
        // edges this query walks).
        let rdeps = crate::index::collect_reverse_dep_files(store, r_uid, &changed, &removed);
        // The batch resolves as an index does: the whole repository's parses,
        // type environments, and the index's resolve filter (dependency rows,
        // re-export barrels and unresolved importers of added files included),
        // joined by the live-graph dependents above.
        let parses: Vec<crate::index::WatcherBatchParse> = prepared_paths
            .iter()
            .filter_map(|path| match path {
                PreparedPath::Replace(file) => Some(crate::index::WatcherBatchParse {
                    rel_path: file.rel_path.clone(),
                    symbols: file.raw_symbols.clone(),
                    references: file.raw_references.clone(),
                    type_bindings: file.type_bindings.clone(),
                    source: file.source.clone(),
                }),
                PreparedPath::Delete { .. } => None,
            })
            .collect();
        let cache_path = crate::sidecar_path(&self.db_path, ".parsed_cache.bin");
        let shared_cache = shared_parsed_cache(&cache_path);
        let batch_resolution = {
            let mut parsed_cache = shared_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            parsed_cache.refresh(&cache_path);
            crate::index::prepare_watcher_batch_resolution(
                &preparation_reader,
                store,
                &self.db_path,
                r_uid,
                crate::index::WatcherBatchResolutionInputs {
                    changed: &changed,
                    removed: &removed,
                    graph_dependents: &rdeps,
                    parses,
                    parsed_cache: &parsed_cache,
                },
            )
        };
        let batch_resolution = match batch_resolution {
            Ok(resolution) => resolution,
            Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
        };
        let resolver_inputs = batch_resolution
            .as_ref()
            .and_then(crate::index::WatcherBatchResolution::resolver_inputs);
        if reconcile_resolver_config
            && resolver_inputs.is_none()
            && batch_resolution
                .as_ref()
                .is_none_or(crate::index::WatcherBatchResolution::has_workspace_sources)
        {
            return Ok(WatchBatchOutcome::Skipped {
                reason: anyhow::anyhow!(
                    "could not prove complete resolver configuration replay; retrying"
                ),
            });
        }
        let previous_resolver_inputs = if batch_resolution.is_some() {
            match store.get_repo_resolver_inputs(r_uid) {
                Ok(proof) => proof,
                Err(reason) => {
                    return Ok(WatchBatchOutcome::Skipped {
                        reason: reason.into(),
                    });
                }
            }
        } else {
            None
        };
        let resolver_inputs_invalidated = previous_resolver_inputs.is_some()
            && resolver_inputs.is_none()
            && batch_resolution.as_ref().is_some_and(|resolution| {
                resolution.observed_resolver_inputs() != previous_resolver_inputs.as_deref()
            });
        let resolver_repair_pending = resolver_inputs_invalidated
            && batch_resolution
                .as_ref()
                .is_some_and(crate::index::WatcherBatchResolution::has_workspace_sources);

        for path in &prepared_paths {
            let valid = match path {
                PreparedPath::Replace(file) => source_snapshot
                    .get(&self.repo_root.join(&file.rel_path))
                    .and_then(|signature| readable_signature(signature))
                    .is_some_and(|(_, hash, _)| hash == file.file.content_hash),
                PreparedPath::Delete { rel_path } => source_snapshot
                    .get(&self.repo_root.join(rel_path))
                    .is_some_and(|signature| {
                        matches!(signature.as_str(), "absent" | "excluded" | "not-file")
                            || signature.starts_with("oversized:")
                            || (parse_skipped.contains(rel_path)
                                && readable_signature(signature).is_some())
                    }),
            };
            if !valid {
                return Ok(WatchBatchOutcome::Skipped {
                    reason: anyhow::anyhow!(
                        "watcher mutation lacks initial input authority; batch must retry"
                    ),
                });
            }
        }
        #[cfg(test)]
        if let Some(observer) = &self.batch_plan_observer {
            observer();
        }
        if let Err(reason) = preparation_reader.ensure_valid() {
            return Ok(WatchBatchOutcome::Skipped { reason });
        }
        let prepare_ms = prepare_started.elapsed().as_millis() as u64;
        if let Err(reason) = self.ensure_not_stopping() {
            return Ok(WatchBatchOutcome::Skipped { reason });
        }
        let wait_started = Instant::now();
        if !admit()? {
            return Ok(WatchBatchOutcome::Unchanged);
        }
        let _timings = BatchMutationTimings {
            prepare_ms,
            lease_wait_ms: wait_started.elapsed().as_millis() as u64,
            publication_started: Instant::now(),
        };
        // Reject a changed graph before taking the publication lease without
        // repeating the full source/probe walk. The authoritative snapshot
        // validation still runs under both mutation and publication ownership.
        if base != (store.graph_generation(), store.index_publication_revision()) {
            return Ok(WatchBatchOutcome::Skipped {
                reason: anyhow::anyhow!(
                    "graph changed while code watcher prepared or waited; batch must be prepared again"
                ),
            });
        }
        match crate::index::watcher_contract_input_snapshot(&reader) {
            Ok(snapshot) if snapshot == contract_plan.observed_input_hashes => {}
            Ok(_) => {
                return Ok(WatchBatchOutcome::Skipped {
                    reason: anyhow::anyhow!(
                        "contract inputs changed while watcher waited for mutation ownership"
                    ),
                });
            }
            Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
        }
        // Never wait for publication while owning the write gate: the
        // incumbent may need that gate to finish. A skipped batch is retained
        // by the ordinary reconciliation/backoff path and prepared afresh.
        let Some(lease) = store.try_acquire_index_publication_lease()? else {
            return Ok(WatchBatchOutcome::Skipped {
                reason: anyhow::anyhow!("publication busy; code watcher batch must retry"),
            });
        };
        match self.verified_registration(store, r_uid) {
            Ok(registration) if registration.is_none() == insert_initial_repo => {}
            Ok(_) => {
                return Ok(WatchBatchOutcome::Skipped {
                    reason: anyhow::anyhow!(
                        "watcher registration changed before publication; retry"
                    ),
                });
            }
            Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
        }
        if insert_initial_repo
            && crate::repo_head::directory_provenance(&self.repo_root, "watch")
                != initial_directory_provenance
        {
            return Ok(WatchBatchOutcome::Skipped {
                reason: anyhow::anyhow!(
                    "watcher directory provenance changed before publication; retry"
                ),
            });
        }
        // Our own lease acquisition advances the publication revision once.
        // Any additional change still indicates an intervening publication.
        let owned_base = (base.0, base.1.wrapping_add(1));
        if let Err(reason) = self.validate_prepared_batch(
            store,
            &reader,
            owned_base,
            &snapshot_paths,
            &source_snapshot,
        ) {
            return Ok(WatchBatchOutcome::Skipped { reason });
        }
        if let Err(reason) = crate::extensions::verify_annotated_symbol_replacements(
            store,
            prepared_paths
                .iter()
                .filter_map(|path| match path {
                    PreparedPath::Replace(file) => Some(file.symbols.iter()),
                    PreparedPath::Delete { .. } => None,
                })
                .flatten()
                .filter_map(crate::extensions::js_ts_symbol_replacement),
        ) {
            return Ok(WatchBatchOutcome::Skipped { reason });
        }
        if manifest_changed {
            // The source publication below already advances the generation.
            // Record manifest debt before it; do not nest another publication.
            crate::manifest::mark_manifest_reconciliation_pending(
                &self.db_path,
                "code watcher manifest edit",
            )?;
        }
        let publication = crate::index::establish_index_publication_marker_on_lease(
            lease,
            Some(&self.db_path),
            "code watcher batch",
            epilogue_io,
        )
        .map_err(anyhow::Error::from)?;
        reject_recovered_publication(&publication)?;
        let retain_directory_provenance =
            store.lookup_repo(r_uid).ok().flatten().is_some_and(|repo| {
                let proof = store.get_repo_directory_provenance(r_uid).ok().flatten();
                proof.is_some()
                    && matches!(
                        crate::repo_head::registered_root_in_store(store, &repo),
                        crate::repo_head::RegisteredRoot::Local { .. }
                    )
            });
        let txn = store
            .begin_transaction()
            .context("begin code watcher batch transaction")?;
        if !retain_directory_provenance {
            GraphStore::set_repo_directory_provenance_on(
                &txn,
                r_uid,
                initial_directory_provenance.as_deref(),
            )
            .context("clear directory provenance for watcher publication")?;
        }
        if insert_initial_repo {
            nestweaver_store::GraphStore::insert_repo_on(
                &txn,
                &nestweaver_schema::Repo {
                    uid: r_uid.to_string(),
                    url: repo_url.to_string(),
                    indexed_sha: "watch".to_string(),
                    staleness_commits_behind: 0,
                    instance_id: self.instance_id.clone(),
                    name: None,
                    root_path: Some(self.repo_root.display().to_string()),
                },
            )
            .context("insert initial watcher Repo node")?;
        }

        if insert_initial_repo {
            GraphStore::set_repo_index_policy_on(&txn, r_uid, &reader.eligibility_fingerprint())
                .context("persist initial watcher source eligibility")?;
        }

        let mut files_processed = 0usize;
        // nw-204: every symbol UID this batch removes, so the epilogue can
        // tombstone the ones that do not come back. Both arms delete — a
        // Replace deletes the file's symbols before re-inserting them.
        let mut deleted_symbol_uids: Vec<String> = Vec::new();
        let mut deleted_symbol_files: Vec<String> = Vec::new();
        for prepared_path in &prepared_paths {
            match prepared_path {
                PreparedPath::Replace(prepared) => {
                    let (symbols, removed) = apply_prepared_code_file(&txn, r_uid, prepared)
                        .with_context(|| format!("apply watched file {}", prepared.rel_path))?;
                    deleted_symbol_uids.extend(removed);
                    deleted_symbol_files.push(prepared.rel_path.clone());
                    tracing::debug!(path = %prepared.rel_path, symbols, "re-indexed file");
                    files_processed += 1;
                }
                PreparedPath::Delete { rel_path } => {
                    let removed = nestweaver_store::GraphStore::delete_symbols_in_file_on(
                        &txn, r_uid, rel_path,
                    )
                    .with_context(|| format!("delete symbols for removed file {rel_path}"))?;
                    let f_uid = nestweaver_schema::file_uid(r_uid, rel_path);
                    nestweaver_store::GraphStore::delete_file_node_on(&txn, &f_uid)
                        .with_context(|| format!("delete removed File node {rel_path}"))?;
                    if !removed.is_empty() {
                        tracing::debug!(
                            path = %rel_path,
                            removed = removed.len(),
                            "deleted symbols for removed file"
                        );
                    }
                    deleted_symbol_uids.extend(removed);
                    deleted_symbol_files.push(rel_path.clone());
                    files_processed += 1;
                }
            }
        }

        if let Some(resolution) = &batch_resolution {
            let resolved = resolution
                .publish_on(&txn, r_uid, &changed)
                .context("publish watcher batch resolution")?;
            tracing::debug!(
                edges = resolved,
                rdeps = rdeps.len(),
                "published watcher batch resolution"
            );
            let previous = previous_resolver_inputs.as_deref();
            if let Some(proof) = resolver_inputs {
                if Some(proof) != previous {
                    GraphStore::set_repo_resolver_inputs_on(&txn, r_uid, proof)
                        .context("publish watcher resolver input proof")?;
                }
            } else if resolver_inputs_invalidated {
                // A partial batch under different inputs invalidates the old
                // proof. A -> B -> A must not certify mixed-context edges.
                GraphStore::clear_repo_resolver_inputs_on(&txn, r_uid)
                    .context("invalidate watcher resolver input proof")?;
            }
        }

        if publish_contracts
            && let Err(error) =
                crate::index::apply_contract_derivation_on(&txn, r_uid, contract_plan)
        {
            drop(txn);
            if let Err(marker_error) =
                store.set_contract_derivation_failed(r_uid, &error.to_string())
            {
                tracing::warn!(
                    "recording watcher contract derivation failure failed: {marker_error}"
                );
            }
            return Err(error).context("apply watcher contract derivation");
        }

        nestweaver_store::GraphStore::mark_regex_scope_dirty_on(&txn, r_uid, false)
            .context("mark watched regex scope dirty")?;

        store
            .commit_transaction(&txn)
            .context("commit code watcher batch transaction")?;
        drop(txn);
        for path in &prepared_paths {
            if let PreparedPath::Replace(file) = path
                && let Some(reason) = &file.partial_parse_reason
            {
                tracing::warn!(path = %file.rel_path, %reason, "published partially parsed file");
            }
        }
        if let Some(resolution) = &batch_resolution {
            resolution.persist_resolution_deps(&self.db_path, r_uid, &removed);
        }
        // A committed replacement cascades away both note mentions and other
        // repositories' inferred links. Record their owed repairs before any
        // fallible publication or evidence stage can return early.
        crate::code_links::mark_code_links_pending(
            &self.db_path,
            &format!("code watcher batch in {repo_url}"),
        );
        crate::cross_repo_links::mark_cross_repo_links_owed(
            store,
            &format!("code watcher batch in {repo_url}"),
        );
        if publish_contracts && let Err(error) = store.clear_contract_derivation_failed(r_uid) {
            tracing::warn!("clearing watcher contract derivation marker failed: {error}");
        }
        // After the commit: a Replace deletes and re-inserts the same UIDs, so
        // the pre-commit graph would report a whole saved file as dead.
        crate::index::tombstone_deleted_symbol_embeddings_after_commit(
            store,
            r_uid,
            &deleted_symbol_files,
            &deleted_symbol_uids,
            "code watcher batch",
        );
        self.finalize_graph_publication_with_io(publication, epilogue_io)
            .map_err(anyhow::Error::from)?;
        let evidence = (|| -> anyhow::Result<()> {
            if publish_contracts {
                let mut specs = crate::index::FileMetaCache::new();
                for (path, hash) in &contract_plan.observed_input_hashes {
                    if !crate::contracts::is_spec_file(path) {
                        continue;
                    }
                    let (mtime_nanos, size_bytes) =
                        reader.file_meta_nanos(Path::new(path))?.ok_or_else(|| {
                            anyhow::anyhow!("published spec vanished before evidence save: {path}")
                        })?;
                    specs.insert(
                        path.clone(),
                        crate::index::CachedFileMeta {
                            mtime_nanos,
                            size_bytes,
                            content_hash: hash.clone(),
                        },
                    );
                }
                anyhow::ensure!(
                    crate::index::watcher_contract_input_snapshot(&reader)?
                        == contract_plan.observed_input_hashes,
                    "contract inputs changed before watcher evidence save"
                );
                self.save_published_spec_evidence(r_uid, &specs)?;
            }

            // The batch's fresh parses join the parse cache (its log), so the
            // whole-graph pass that follows re-reads none of these files.
            let parses: Vec<(String, crate::parsed_cache::CachedParseResult)> = prepared_paths
                .iter()
                .filter_map(|path| match path {
                    PreparedPath::Replace(file) => Some((
                        file.file.content_hash.clone(),
                        crate::parsed_cache::CachedParseResult {
                            symbols: file.raw_symbols.clone(),
                            references: file.raw_references.clone(),
                            type_bindings: file.type_bindings.clone(),
                            partial_parse_reason: file.partial_parse_reason.clone(),
                        },
                    )),
                    PreparedPath::Delete { .. } => None,
                })
                .collect();
            crate::parsed_cache::append_entries_checked(
                &crate::sidecar_path(&self.db_path, ".parsed_cache.bin"),
                parses.iter().map(|(hash, entry)| (hash.as_str(), entry)),
            )?;
            if insert_initial_repo {
                match self.record_initial_resolver_generation(store, r_uid, repo_url) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(repo = %r_uid, "initial watcher graph has partial source coverage; resolver generation remains unrecorded")
                    }
                    Err(error) => {
                        tracing::warn!(repo = %r_uid, %error, "cannot prove initial watcher resolver coverage")
                    }
                }
            }
            Ok(())
        })();
        if let Err(reason) = evidence {
            {
                let mut replay = self
                    .committed_replay_paths
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                replay.extend(relevant.iter().cloned());
                replay.sort();
                replay.dedup();
            }
            if let Err(error) = self.save_resolution_debt(r_uid, &relevant) {
                tracing::warn!(%error, "persisting committed watcher replay paths failed");
            }
            if let Err(error) = store.set_contract_derivation_failed(
                r_uid,
                &format!("committed watcher evidence repair: {reason:#}"),
            ) {
                tracing::warn!(%error, "recording committed watcher repair marker failed");
            }
            self.record_debt(&relevant, &[], Some(&format!("{reason:#}")));
            return Ok(WatchBatchOutcome::PublishedPending {
                files_processed,
                reason,
            });
        }
        if resolver_repair_pending {
            return Ok(WatchBatchOutcome::PublishedPending {
                files_processed,
                reason: anyhow::anyhow!(
                    "resolver configuration changed during partial source replay; whole-repository repair remains pending"
                ),
            });
        }
        Ok(WatchBatchOutcome::Published { files_processed })
    }

    fn publish_manifest_invalidation(
        &self,
        store: &GraphStore,
        r_uid: &str,
    ) -> anyhow::Result<bool> {
        let Some(lease) = store.try_acquire_index_publication_lease()? else {
            return Ok(false);
        };
        match self.verified_registration(store, r_uid) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(WatchOwnershipRefused(
                    "watcher registration disappeared before manifest publication".into(),
                )
                .into());
            }
            Err(error) => return Err(WatchOwnershipRefused(format!("{error:#}")).into()),
        }
        crate::manifest::mark_manifest_reconciliation_pending(
            &self.db_path,
            "code watcher manifest edit",
        )?;
        let publication = crate::manifest::begin_graph_mutation_publication_on_lease(
            store,
            lease,
            "manifest watcher invalidation".to_owned(),
            None,
            false,
        )?;
        let outcome = publication.finish(true)?;
        anyhow::ensure!(
            !outcome.is_degraded(),
            "manifest source edit committed with degraded generation publication: {:?}",
            outcome.warnings
        );
        tracing::info!(repo = %r_uid, "manifest source changed; complete daemon derivation pending");
        Ok(true)
    }

    /// Exact optional config reads used by workspace/alias discovery, including
    /// missing root configs and extends targets. This is event selection only;
    /// never publish resolver facts from this unguarded discovery pass.
    fn resolver_probe_paths(
        &self,
        reader: &crate::content_reader::FilesystemReader,
        files: &[PathBuf],
    ) -> anyhow::Result<(HashSet<PathBuf>, HashSet<PathBuf>)> {
        #[cfg(test)]
        RESOLVER_PROBE_PASSES.with(|passes| passes.set(passes.get() + 1));
        self.ensure_not_stopping()?;
        let probed = std::cell::RefCell::new(HashSet::new());
        let event_only = std::cell::RefCell::new(HashSet::new());
        // Only a conventional root binary and library use Cargo metadata for
        // call resolution. Preserve standard probes even without source files:
        // absent and symlinked config paths still participate in admission.
        let include_rust =
            crate::index::has_rust_root_targets(files.iter().filter_map(|path| path.to_str()));
        let include_standard = !include_rust
            || files
                .iter()
                .filter_map(|path| detect_language(path))
                .any(crate::index::language_uses_workspace_context);
        let _ = nestweaver_resolver::discover_workspace_context_with_files_for_languages(
            files,
            |relative| {
                let normalized = preparation_relative_path(relative).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "workspace input escapes watcher root",
                    )
                })?;
                self.ensure_not_stopping().map_err(std::io::Error::other)?;
                let logical = self.repo_root.join(normalized);
                probed.borrow_mut().insert(logical.clone());
                // Preserve the reader's authority, then trace the original path:
                // canonicalization alone loses symlink and traversal-directory
                // dependencies. Directory events never become file signatures.
                reader
                    .contained_path(relative)
                    .map_err(std::io::Error::other)?;
                let (physical, directories) = resolver_config_event_path(&self.repo_root, &logical)
                    .map_err(std::io::Error::other)?;
                probed.borrow_mut().insert(physical);
                event_only.borrow_mut().extend(directories);
                reader.read_file(relative).map_err(std::io::Error::other)
            },
            include_standard,
            include_rust,
        );
        self.ensure_not_stopping()?;
        Ok((probed.into_inner(), event_only.into_inner()))
    }

    fn event_snapshot_paths(
        &self,
        store: &GraphStore,
        r_uid: &str,
        events: &[PathBuf],
    ) -> anyhow::Result<Vec<PathBuf>> {
        let mut paths = events.to_vec();
        paths.extend(
            store
                .list_files_by_repo(r_uid)?
                .into_iter()
                .map(|(_, path)| self.repo_root.join(path)),
        );
        paths.extend(
            store
                .list_contracts(Some(r_uid))?
                .into_iter()
                .map(|contract| self.repo_root.join(contract.source_path)),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn batch_input_snapshot(
        &self,
        reader: &crate::content_reader::FilesystemReader,
        paths: &[PathBuf],
    ) -> anyhow::Result<BatchInputSnapshot> {
        self.batch_input_snapshot_with_probes(reader, paths)
            .map(|(snapshot, _)| snapshot)
    }

    fn batch_input_snapshot_with_probes(
        &self,
        reader: &crate::content_reader::FilesystemReader,
        paths: &[PathBuf],
    ) -> anyhow::Result<(BatchInputSnapshot, HashSet<PathBuf>)> {
        use std::io::Read;
        // Resolution/type environments can depend on unchanged peers in any
        // supported language. Freeze the complete eligible input set as well
        // as event paths (including absent/excluded events), and enumerate it
        // again after admission to detect new peers or changed ignore policy.
        let mut paths = paths.to_vec();
        let mut listed = reader.list_files()?;
        listed.sort();
        listed.dedup();
        paths.extend(
            listed
                .iter()
                .filter(|path| is_watcher_input(path) || crate::manifest::is_manifest_input(path))
                .map(|path| self.repo_root.join(path)),
        );
        // Discover precisely the workspace files/probes the real resolver uses,
        // including nested Go modules and custom tsconfig extends filenames.
        // This context is discarded: only later hash-bound reads may supply
        // preparation facts. Absent probes are recorded as inputs too.
        let (probed, event_only) = self.resolver_probe_paths(reader, &listed)?;
        paths.extend(probed.iter().cloned());
        self.ensure_not_stopping()?;
        paths.sort();
        paths.dedup();
        let hidden = sources_hidden_from_walk(
            &self.repo_root,
            paths
                .iter()
                .filter(|path| path.is_file())
                .filter_map(|path| path.strip_prefix(&self.repo_root).ok()),
        );
        let mut inputs = std::collections::BTreeMap::new();
        for path in &paths {
            self.ensure_not_stopping()?;
            let Ok(relative) = path.strip_prefix(&self.repo_root) else {
                continue;
            };
            let observed = (|| -> anyhow::Result<String> {
                Ok(
                    if !probed.contains(path)
                        && (source_policy_exclusion(reader, &self.repo_root, path)?.is_some()
                            || hidden.contains(relative))
                    {
                        "excluded".to_owned()
                    } else {
                        // Explicit workspace config reads have always followed
                        // contained paths even when the source walk excludes
                        // them (for example node_modules/shared/tsconfig).
                        let observed_path = if probed.contains(path) {
                            reader.contained_path(relative)?;
                            resolver_config_event_path(&self.repo_root, path)?.0
                        } else {
                            path.clone()
                        };
                        match std::fs::symlink_metadata(&observed_path) {
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::NotADirectory
                                ) =>
                            {
                                "absent".to_owned()
                            }
                            Err(error) => return Err(error.into()),
                            Ok(meta) if !meta.is_file() => "not-file".to_owned(),
                            Ok(meta) if meta.len() > reader.max_source_file_bytes() => {
                                format!("oversized:{}", meta.len())
                            }
                            Ok(_) => {
                                let mut bytes = Vec::new();
                                std::fs::File::open(&observed_path)?
                                    .take(reader.max_source_file_bytes().saturating_add(1))
                                    .read_to_end(&mut bytes)?;
                                if bytes.len() as u64 > reader.max_source_file_bytes() {
                                    format!("oversized:{}", bytes.len())
                                } else {
                                    let raw_hash = crate::hash::blake3_hex_bytes(&bytes);
                                    let raw_len = bytes.len();
                                    match crate::content_reader::decode_source_bytes(
                                        relative, bytes,
                                    ) {
                                        Ok(source)
                                            if source.len() as u64
                                                <= reader.max_source_file_bytes() =>
                                        {
                                            format!(
                                                "readable:{raw_hash}:{}:{raw_len}",
                                                crate::hash::blake3_hex(&source)
                                            )
                                        }
                                        Ok(source) => format!("oversized:{}", source.len()),
                                        Err(error)
                                            if error
                                                .is::<crate::content_reader::BinarySource>() =>
                                        {
                                            format!("binary:{raw_hash}")
                                        }
                                        Err(error) => return Err(error),
                                    }
                                }
                            }
                        }
                    },
                )
            })();
            let value = match observed {
                Ok(value) => value,
                Err(error) => {
                    // Best-effort startup deliberately retains/discloses
                    // inaccessible peers instead of treating them as deletes
                    // or blocking unrelated source updates. Resolution uses
                    // cached graphed parses/protected graph symbols for them.
                    // Freeze the inaccessible state too: a readability change
                    // while waiting still invalidates the prepared batch.
                    if let Some(io) = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                    {
                        format!("inaccessible:{:?}:{:?}", io.kind(), io.raw_os_error())
                    } else {
                        return Err(error);
                    }
                }
            };
            inputs.insert(path.clone(), value);
        }
        Ok((
            BatchInputSnapshot {
                signatures: inputs,
                files: listed,
            },
            probed.union(&event_only).cloned().collect(),
        ))
    }

    fn validate_prepared_batch(
        &self,
        store: &GraphStore,
        reader: &crate::content_reader::FilesystemReader,
        base: (u64, u64),
        paths: &[PathBuf],
        expected: &BatchInputSnapshot,
    ) -> anyhow::Result<()> {
        self.ensure_not_stopping()?;
        anyhow::ensure!(
            base == (store.graph_generation(), store.index_publication_revision()),
            "graph changed while code watcher prepared or waited; batch must be prepared again"
        );
        anyhow::ensure!(
            *expected == self.batch_input_snapshot(reader, paths)?,
            "source or eligibility changed while code watcher prepared or waited; batch must be prepared again"
        );
        Ok(())
    }

    fn process_batch_and_notify(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        relevant: &[PathBuf],
        epilogue_io: &dyn crate::index::IndexEpilogueIo,
        on_change: Option<&dyn Fn()>,
    ) -> Result<WatchBatchOutcome, anyhow::Error> {
        let mut mutation_lease = None;
        let outcome = self.process_batch_with_plan_and_admission(
            store,
            r_uid,
            repo_url,
            relevant,
            epilogue_io,
            None,
            true,
            true,
            false,
            || {},
            || {
                mutation_lease = self.acquire_mutation_lease("watch_code_batch")?;
                Ok(true)
            },
        )?;
        if matches!(
            outcome,
            WatchBatchOutcome::Published { .. } | WatchBatchOutcome::PublishedPending { .. }
        ) && let Some(callback) = on_change
        {
            callback();
        }
        drop(mutation_lease);
        Ok(outcome)
    }

    /// nw-664: the sources whose graph state no longer matches disk, for the
    /// code watcher to replay as its first batch — the code twin of nw-653's
    /// `index_md::vault_startup_drift`.
    ///
    /// A watcher learns about changes only through events, and events that
    /// arrive while nothing listens (daemon down, laptop asleep, a crash) are
    /// gone. Only a COLD repo used to get a startup snapshot, so an indexed
    /// repo stayed stale until each file was touched again. Startup therefore
    /// diffs disk against the graph:
    ///
    /// - a source the graph has no File for (a lost create), unless it could
    ///   never be graphed: oversized or binary (the index skips and discloses
    ///   those) or recorded unindexable at this mtime by an earlier replay;
    /// - a graphed source whose content differs from the graph's
    ///   `content_hash` (a lost edit);
    /// - a graphed source whose file no longer exists (a lost delete). Only
    ///   inferred from an empty scan only when the registered root is verified
    ///   and each absent path is proved through readable, non-symlink parents;
    ///   otherwise an empty scan may be an unmounted tree (nw-287). Only on
    ///   `NotFound`, so a file under a directory the walk could not read
    ///   (nw-651: EACCES, or an execute-only dir it could stat) is kept.
    ///
    /// Cheap: ONE walk through the index's own `FilesystemReader` (SKIP_DIRS,
    /// gitignore, `[[repos]] exclude`), one `stat` per source against the
    /// `<db>.filemeta.json` cache the index keeps, and a read + BLAKE3 hash
    /// only where the stat moved (a file the watcher re-parsed since the last
    /// index has a stale filemeta entry, so the hash is compared with the
    /// GRAPH, which is what actually has to match). Nothing is parsed here.
    ///
    /// Why not `indexed_sha` vs `HEAD` plus `git status`: watcher batches do
    /// not advance `indexed_sha`, and the graph routinely holds uncommitted
    /// edits the watcher ingested, so a git diff answers "what changed since
    /// the last full index", not "what does the graph lack". It also would not
    /// cover non-git repos. The stat/hash comparison answers the right
    /// question for both.
    ///
    /// Scope: supported SOURCE files, the inputs that carry File nodes.
    ///
    /// nw-664 review: ONE bad file must not block the rest. A source that
    /// cannot be read (EACCES, an I/O fault) is NOT drift — replaying it made
    /// the batch skip every path, so the real lost edits beside it never
    /// landed and the replay retried forever. It is left as the graph has it
    /// (nw-651: unread is not deleted) and returned in `unreadable` for the
    /// caller to disclose; the next start reads it again. A graphed source
    /// turned binary is treated the same way, matching the live batch, which
    /// keeps a file's previous symbols when the reader refuses it; an
    /// ungraphed binary one is remembered by stamp, not re-read per start.
    ///
    /// Checks the stop flag per file: a shutdown mid-walk is a refusal.
    fn startup_drift(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
    ) -> Result<CodeStartupDrift, anyhow::Error> {
        let indexed: std::collections::HashMap<String, String> = store
            .list_file_hashes_by_repo(r_uid)
            .context("list indexed repo files")?
            .into_iter()
            .collect();
        let filemeta = crate::index::load_filemeta_sidecar(&crate::sidecar_path(
            &self.db_path,
            ".filemeta.json",
        ))
        .repos
        .remove(r_uid)
        .unwrap_or_default();
        let unindexable = crate::index_md::load_code_unindexable_stamps(&self.db_path);
        let reader = self.reader_for(repo_url)?;
        let listed = reader
            .list_files()
            .context("list files for code watcher startup reconciliation")?;
        let remembered_paths = self
            .committed_replay_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut directory_entries = HashMap::new();
        let verified_empty = listed.is_empty()
            && (self.repo_root.join(".git").exists()
                || store.get_repo_directory_provenance(r_uid)?.is_some())
            && matches!(self.verified_registration(store, r_uid), Ok(Some(_)))
            && indexed.keys().all(|path| {
                verified_missing_path(&self.repo_root, Path::new(path), &mut directory_entries)
            });
        let max_bytes = reader.max_source_file_bytes();
        let known_spec_paths: HashSet<String> = store
            .list_contracts(Some(r_uid))?
            .into_iter()
            .map(|contract| contract.source_path)
            .collect();
        let is_policy_skip = |error: &anyhow::Error| {
            error
                .downcast_ref::<crate::content_reader::BinarySource>()
                .is_some()
                || error
                    .downcast_ref::<crate::content_reader::SourceTooLarge>()
                    .is_some()
        };
        let mut seen = HashSet::new();
        let mut drift = CodeStartupDrift {
            verified_empty,
            ..CodeStartupDrift::default()
        };
        let languages: HashSet<_> = indexed
            .keys()
            .filter_map(|path| detect_language(Path::new(path)))
            .collect();
        let include_rust = crate::index::has_rust_root_targets(indexed.keys().map(String::as_str));
        if include_rust
            || languages
                .iter()
                .copied()
                .any(crate::index::language_uses_workspace_context)
        {
            let current = crate::index::resolver_inputs_for_inventory(
                &reader,
                languages,
                &listed,
                include_rust,
            )?
            .context("resolver configuration inputs are unavailable for startup reconciliation")?;
            drift.resolver_config_changed =
                store.get_repo_resolver_inputs(r_uid)?.as_deref() != Some(current.as_str());
            // The source scan deliberately does not infer mass deletion from
            // an empty inventory. A config replay must preserve that guard.
            anyhow::ensure!(
                !drift.resolver_config_changed || !listed.is_empty() || verified_empty,
                "cannot reconcile resolver configuration with an empty repository inventory"
            );
        }
        for rel_path in listed {
            if self.stop_flag.load(Ordering::Relaxed) {
                return Err(WatchMutationRefused.into());
            }
            let rel_str = rel_path.to_string_lossy().into_owned();
            seen.insert(rel_str.clone());
            let abs_path = self.repo_root.join(&rel_path);
            if crate::contracts::is_spec_file(&abs_path.to_string_lossy()) {
                let source = match reader.read_file(&rel_path) {
                    Ok(source) => source,
                    Err(error) if is_policy_skip(&error) => {
                        drift.spec_changed |=
                            filemeta.contains_key(&rel_str) || known_spec_paths.contains(&rel_str);
                        if indexed.contains_key(&rel_str) {
                            drift.replay.push(abs_path);
                        }
                        continue;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("read stopped-window spec {}", rel_path.display())
                        });
                    }
                };
                let hash = crate::hash::blake3_hex(&source);
                drift.spec_changed |= filemeta
                    .get(&rel_str)
                    .is_none_or(|cached| cached.content_hash != hash);
                if is_supported_source(&abs_path)
                    && indexed
                        .get(&rel_str)
                        .is_none_or(|recorded| recorded != &hash)
                {
                    drift.replay.push(abs_path);
                }
                continue;
            }
            if !is_supported_source(&abs_path) {
                continue;
            }
            let recorded = indexed.get(&rel_str);
            match source_policy_exclusion(&reader, &self.repo_root, &abs_path) {
                Ok(Some(_)) => {
                    // The batch retracts an excluded file's stale coverage;
                    // one the graph does not hold has nothing to retract.
                    if recorded.is_some() {
                        drift.replay.push(abs_path);
                    }
                    continue;
                }
                Ok(None) => {}
                // nw-664 final review: the policy check stats every path
                // component, and an EACCES there used to fail the WHOLE
                // drift — retried on backoff forever while the real lost
                // edits beside it never landed. It is the unreadable case:
                // disclosed, left as the graph has it, the rest reconciled.
                Err(error) => {
                    drift.unreadable.push((abs_path, format!("{error:#}")));
                    continue;
                }
            }
            // Vanished since the walk: its deletion is an event of its own.
            let Ok(Some((mtime_nanos, size_bytes))) = reader.file_meta_nanos(&rel_path) else {
                continue;
            };
            let remembered = remembered_paths.binary_search(&abs_path).is_ok();
            let drifted = match recorded {
                Some(hash) => {
                    let stat_matches = filemeta.get(&rel_str).is_some_and(|cached| {
                        cached.mtime_nanos == mtime_nanos
                            && cached.size_bytes == size_bytes
                            && &cached.content_hash == hash
                    });
                    // An explicit skipped event can be a chmod, which leaves
                    // mtime and size unchanged. Check its readability before
                    // it can re-enter the replay and block its readable peers.
                    if (stat_matches || hash.is_empty()) && !remembered {
                        // No recorded hash: leave it alone rather than
                        // re-parse it on every start (nw-653's rule).
                        false
                    } else if size_bytes > max_bytes {
                        // Grown past the cap: the batch retracts it.
                        true
                    } else {
                        match reader.read_file(&rel_path) {
                            Ok(source) => crate::hash::blake3_hex(&source) != *hash,
                            // Unreadable or turned binary: a live batch keeps
                            // the previously indexed symbols for a file the
                            // reader cannot handle (and skips), so the replay
                            // must not carry it either — disclosed instead.
                            Err(error) => {
                                drift.unreadable.push((abs_path, format!("{error:#}")));
                                continue;
                            }
                        }
                    }
                }
                None => {
                    let stamp = code_source_stamp(mtime_nanos, size_bytes);
                    if size_bytes > max_bytes
                        || (!remembered && unindexable.get(&abs_path) == Some(&stamp))
                    {
                        false
                    } else {
                        match reader.read_file(&rel_path) {
                            Ok(_) => true,
                            Err(error) if is_policy_skip(&error) => {
                                drift.unindexable.push((abs_path, stamp));
                                continue;
                            }
                            Err(error) => {
                                drift.unreadable.push((abs_path, format!("{error:#}")));
                                continue;
                            }
                        }
                    }
                }
            };
            if drifted {
                drift.replay.push(abs_path);
            }
        }
        // A verified Git checkout can prove each missing path by enumerating
        // its ancestors; an empty scan on its own remains inconclusive.
        if !seen.is_empty() || verified_empty {
            // A graphed source the walk no longer lists either vanished (the
            // batch deletes it) or is still on disk. On disk, it is retracted
            // only when the walk HIDES it (an ignore rule added while nothing
            // was watching) or policy now excludes it; one under a directory
            // the walk cannot read is left as the graph has it.
            let mut present = Vec::new();
            for rel_str in indexed.keys().filter(|path| !seen.contains(*path)) {
                let abs_path = self.repo_root.join(rel_str);
                match std::fs::symlink_metadata(&abs_path) {
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        if !verified_empty
                            || verified_missing_path(
                                &self.repo_root,
                                Path::new(rel_str),
                                &mut directory_entries,
                            )
                        {
                            drift.replay.push(abs_path);
                        }
                    }
                    Ok(meta) if meta.is_file() && is_supported_source(&abs_path) => {
                        present.push(PathBuf::from(rel_str));
                    }
                    _ => {}
                }
            }
            let hidden =
                sources_hidden_from_walk(&self.repo_root, present.iter().map(PathBuf::as_path));
            for rel in present {
                let abs_path = self.repo_root.join(&rel);
                if hidden.contains(&rel)
                    || matches!(
                        source_policy_exclusion(&reader, &self.repo_root, &abs_path),
                        Ok(Some(_))
                    )
                {
                    drift.replay.push(abs_path);
                }
            }
        }
        if !seen.is_empty() || verified_empty {
            let old_specs: HashSet<String> = filemeta
                .keys()
                .filter(|path| crate::contracts::is_spec_file(path))
                .cloned()
                .chain(
                    store
                        .list_contracts(Some(r_uid))?
                        .into_iter()
                        .map(|contract| contract.source_path)
                        .filter(|path| crate::contracts::is_spec_file(path)),
                )
                .collect();
            for path in old_specs.iter().filter(|path| !seen.contains(*path)) {
                let absolute = self.repo_root.join(path);
                let relative = Path::new(path);
                if !reader.accepts_path(relative)
                    || !path_not_gitignored(&self.repo_root, relative)?
                    || path_has_symlink(&self.repo_root, relative)?
                {
                    drift.spec_changed = true;
                    continue;
                }
                match std::fs::symlink_metadata(&absolute) {
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        if !verified_empty
                            || verified_missing_path(
                                &self.repo_root,
                                relative,
                                &mut directory_entries,
                            )
                        {
                            drift.spec_changed = true;
                        }
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("inspect incumbent startup spec {}", absolute.display())
                        });
                    }
                    Ok(_) => {
                        // A readable incumbent omitted by the scanner is also
                        // inconclusive; never silently retract its contracts.
                        anyhow::bail!(
                            "incumbent spec omitted from startup scan: {}",
                            absolute.display()
                        );
                    }
                }
            }
        }
        let unreadable_paths: HashSet<_> = drift
            .unreadable
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        for path in remembered_paths {
            let relative = path
                .strip_prefix(&self.repo_root)
                .context("committed watcher replay path escapes repository")?;
            anyhow::ensure!(
                relative
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_))),
                "invalid committed watcher replay path"
            );
            if !reader.accepts_path(relative) || unreadable_paths.contains(&path) {
                continue;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => continue,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    drift.unreadable.push((path, error.to_string()));
                    continue;
                }
            }
            drift.replay.push(path);
        }
        if let Some(bytes) = read_resolution_debt(&self.resolution_debt_path(r_uid))? {
            for path in decode_resolution_debt(&bytes)? {
                let relative = Path::new(&path);
                if reader.accepts_path(relative) {
                    drift.replay.push(self.repo_root.join(relative));
                }
            }
        }
        drift.replay.sort();
        drift.replay.dedup();
        drift.unreadable.sort();
        Ok(drift)
    }

    fn remember_skipped_paths(&self, events: &[PathBuf]) {
        let mut paths = self
            .committed_replay_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        paths.extend(
            events
                .iter()
                .filter(|path| {
                    // Recompute directory events from the current inventory.
                    // Retaining a directory can replay an unreadable subtree
                    // forever and block unrelated source edits.
                    path.strip_prefix(&self.repo_root).is_ok_and(|relative| {
                        !relative.as_os_str().is_empty()
                            && relative
                                .components()
                                .all(|part| matches!(part, std::path::Component::Normal(_)))
                    }) && is_watcher_input(path)
                        && match std::fs::symlink_metadata(path) {
                            Ok(meta) => !meta.is_dir(),
                            Err(error) => matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ),
                        }
                })
                .cloned(),
        );
        paths.sort();
        paths.dedup();
    }

    /// nw-664: one startup reconciliation attempt, mirroring the brain
    /// watcher's (nw-653). `Ok(None)` means the graph now matches disk (bar
    /// any disclosed unreadable source) and no retry is owed; `Ok(Some(_))`
    /// means it failed, was disclosed through nw-653's
    /// `reconciliation_pending` status channel (under this repo's `code:`
    /// key) and is owed a retry with backoff. `Err` only for a shutdown
    /// refusal, which ends the watcher.
    ///
    /// Every attempt, retries included, recomputes the drift: disk may have
    /// moved on, and the unreadable disclosure must describe it now.
    ///
    /// The drifted paths go through `process_batch_and_notify` — the seam
    /// every live batch uses — so reverse-dependent resolution, contracts,
    /// publication, tombstones and the change callback behave identically.
    fn attempt_reconciliation(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        on_change: Option<&dyn Fn()>,
        failures: u32,
    ) -> Result<Option<crate::watcher::PendingReconciliation>, anyhow::Error> {
        // nw-664 review: a repo removed or pruned while a retry was owed is
        // owed nothing. The batch would re-create its Repo node (the cold
        // path's `insert_initial_repo`) and rewrite the debt removal cleared.
        if matches!(store.lookup_repo(r_uid), Ok(None)) {
            self.committed_replay_paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            tracing::info!(
                repo = %self.repo_root.display(),
                "CodeWatcher: repo no longer in the graph; dropping its startup reconciliation"
            );
            crate::index_md::record_code_reconciliation_debt(
                &self.db_path,
                &self.repo_root,
                Vec::new(),
            );
            return Ok(None);
        }
        let drift = match self.startup_drift(store, r_uid, repo_url) {
            Err(error) if error.downcast_ref::<WatchMutationRefused>().is_some() => {
                return Err(error);
            }
            drift => drift,
        };
        let (paths, unreadable, error) = match drift {
            Ok(drift) => {
                crate::index_md::record_code_unindexable_stamps(
                    &self.db_path,
                    &[],
                    &drift.unindexable,
                );
                let startup_drift =
                    !drift.replay.is_empty() || drift.spec_changed || drift.resolver_config_changed;
                // A committed batch normally writes its evidence debt to
                // disk. Keep the watcher retry when that write itself failed:
                // the new queue owner could not recover memory-only evidence
                // after a restart.
                let transferable = startup_drift
                    && !drift.verified_empty
                    && (self
                        .committed_replay_paths
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_empty()
                        || self.resolution_debt_path(r_uid).is_file());
                if transferable
                    && self.delegate_reindex(store, r_uid, drift.replay.len(), true, false, true)
                {
                    self.committed_replay_paths
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    return Ok(None);
                }
                let replayed = self.replay_startup(store, r_uid, repo_url, &drift, on_change);
                match replayed {
                    // Shutdown, not a failure: no debt to record, and every
                    // caller exits on an error here.
                    Ok(WatchBatchOutcome::Skipped { reason })
                        if reason.downcast_ref::<WatchBatchStopped>().is_some() =>
                    {
                        return Err(reason);
                    }
                    Ok(WatchBatchOutcome::Skipped { reason }) => {
                        (Some(drift.replay), drift.unreadable, reason)
                    }
                    Ok(WatchBatchOutcome::PublishedPending { reason, .. }) => {
                        (Some(drift.replay), drift.unreadable, reason)
                    }
                    Ok(_) => {
                        self.committed_replay_paths
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clear();
                        self.record_unindexable_after_replay(store, r_uid, repo_url, &drift.replay);
                        self.record_debt(&[], &drift.unreadable, None);
                        self.report_batch(None);
                        return Ok(None);
                    }
                    Err(error) if error.downcast_ref::<WatchMutationRefused>().is_some() => {
                        return Err(error);
                    }
                    Err(error) => (Some(drift.replay), drift.unreadable, error),
                }
            }
            Err(error) => (None, Vec::new(), error),
        };
        let failures = failures.saturating_add(1);
        let delay = crate::watcher::reconcile_retry_delay(self.reconcile_retry_base, failures);
        let message = format!("{error:#}");
        self.report_batch(Some(&message));
        tracing::error!(
            repo = %self.repo_root.display(),
            error = %message,
            failures,
            retry_in_ms = delay.as_millis() as u64,
            "CodeWatcher startup reconciliation failed; sources changed while no watcher \
             ran are missing or stale until it succeeds (retrying; forced indexing with the \
             same repository, database and configuration can also repair it)"
        );
        // An uncomputable drift is disclosed against the repo root itself.
        self.record_debt(
            paths
                .as_deref()
                .filter(|paths| !paths.is_empty())
                .unwrap_or(std::slice::from_ref(&self.repo_root)),
            &unreadable,
            Some(&message),
        );
        Ok(Some(crate::watcher::PendingReconciliation {
            paths,
            also_replay: Vec::new(),
            failures,
            next_attempt: Instant::now() + delay,
        }))
    }

    /// Reuse one canonical contract plan across bounded source write leases.
    /// Manifest inputs are captured before any graph generation advances and
    /// only complete, verified metadata is published after the final chunk.
    fn replay_startup(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        drift: &CodeStartupDrift,
        on_change: Option<&dyn Fn()>,
    ) -> anyhow::Result<WatchBatchOutcome> {
        if self.stop_flag.load(Ordering::Acquire) {
            return Err(WatchMutationRefused.into());
        }
        match self.verified_registration(store, r_uid) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(WatchBatchOutcome::Unchanged),
            Err(reason) => return Ok(WatchBatchOutcome::Skipped { reason }),
        }
        let reader = self.reader_for(repo_url)?;
        let manifest_check = crate::manifest::working_tree_manifest_requires_reconciliation(
            store,
            &self.db_path,
            r_uid,
            &reader,
        );
        let mut manifest_error = manifest_check
            .as_ref()
            .err()
            .map(|error| format!("{error:#}"));
        let manifest_changed = manifest_check.unwrap_or(true);
        // Carry only an identity/generation/completeness-validated predecessor.
        // Missing or invalid coverage stays owed to the existing daemon recovery;
        // this watcher must not rebuild or bless unrelated repository metadata.
        let live: HashSet<_> = store
            .list_repos(None)?
            .into_iter()
            .map(|repo| repo.uid)
            .collect();
        let predecessor = crate::manifest::current_manifest_snapshot(store, &self.db_path)
            .ok()
            .filter(|manifests| live == manifests.keys().cloned().collect());
        let manifest_changed = manifest_changed || predecessor.is_none();
        // An interrupted bounded replay may have committed every remaining
        // changed file while leaving the final contract pass owed. Recovery
        // must consume that scoped debt even when disk has no new drift.
        let source_publication = !drift.replay.is_empty()
            || drift.spec_changed
            || drift.resolver_config_changed
            || !store.contract_derivation_failures(Some(r_uid))?.is_empty();
        let manifest_capture = if (manifest_changed || source_publication) && predecessor.is_some()
        {
            let mut budget = 32 * 1024 * 1024;
            match crate::manifest::capture_manifest_inputs(
                &self.reader_for(repo_url)?.strict_enumeration(),
                &mut budget,
                Instant::now() + Duration::from_secs(60),
            ) {
                Ok(inputs) => Some(inputs),
                Err(error) => {
                    manifest_error = Some(format!("{error:#}"));
                    None
                }
            }
        } else {
            None
        };
        let manifest_invalidate =
            (manifest_changed || source_publication || manifest_error.is_some())
                && (predecessor.is_some()
                    || crate::manifest::manifest_debt_revision(&self.db_path)?.is_none());
        let contract_plan = if source_publication {
            #[cfg(test)]
            if let Some(observer) = &self.contract_plan_observer {
                observer();
            }
            Some(crate::index::prepare_watcher_contract_derivation(
                &reader, r_uid, repo_url,
            )?)
        } else {
            None
        };
        if contract_plan.is_none() && !manifest_invalidate {
            return Ok(WatchBatchOutcome::Unchanged);
        }
        if manifest_invalidate {
            let reason = manifest_error
                .as_ref()
                .map(|error| format!("stopped-window manifest inputs unavailable: {error}"))
                .unwrap_or_else(|| "stopped-window manifest reconciliation".to_owned());
            crate::manifest::mark_manifest_reconciliation_pending(&self.db_path, &reason)?;
        }
        let manifest_revision = crate::manifest::manifest_debt_revision(&self.db_path)?;
        // A config repair changes all eligible callers. Publish its graph and
        // evidence together, without stamping a mixture of chunk contexts.
        let chunk_size = if drift.resolver_config_changed {
            drift.replay.len().max(1)
        } else {
            128
        };
        let chunks = drift.replay.len().div_ceil(chunk_size).max(1);
        // Once all targets exist, repeat bounded source replacement/resolution
        // so imports from an earlier chunk can reach new later-chunk symbols.
        // Persist the whole replay set before its first commit: content hashes
        // alone cannot recover those edges after interruption between chunks.
        let total_chunks = if chunks > 1 { chunks * 2 } else { chunks };
        let mut processed = 0;
        for index in 0..total_chunks {
            if self.stop_flag.load(Ordering::Acquire) {
                return Err(WatchMutationRefused.into());
            }
            let mut mutation_lease = None;
            let last = index + 1 == total_chunks;
            if let Some(plan) = &contract_plan {
                let mut ownership_error = None;
                let start = ((index % chunks) * chunk_size).min(drift.replay.len());
                let end = (start + chunk_size).min(drift.replay.len());
                let outcome = self.process_batch_with_plan_and_admission(
                    store,
                    r_uid,
                    repo_url,
                    &drift.replay[start..end],
                    &crate::index::FileSystemIndexEpilogueIo,
                    Some(plan),
                    last,
                    index == 0,
                    drift.resolver_config_changed,
                    || {},
                    || {
                        mutation_lease = self.acquire_mutation_lease("watch_code_batch")?;
                        // Re-check after waiting; a queued replay cannot recreate a removed repo.
                        if store.lookup_repo(r_uid)?.is_none() {
                            return Ok(false);
                        }
                        if let Err(reason) = self.verified_registration(store, r_uid) {
                            ownership_error = Some(reason);
                            return Ok(false);
                        }
                        if index == 0 && chunks > 1 {
                            self.save_resolution_debt(r_uid, &drift.replay)?;
                            store.set_contract_derivation_failed(
                                r_uid,
                                "bounded startup source replay is in progress",
                            )?;
                        }
                        Ok(true)
                    },
                )?;
                if let Some(reason) = ownership_error {
                    return Ok(WatchBatchOutcome::Skipped { reason });
                }
                match outcome {
                    WatchBatchOutcome::Published { files_processed } => {
                        processed += files_processed
                    }
                    WatchBatchOutcome::Skipped { reason } => {
                        return Ok(WatchBatchOutcome::Skipped { reason });
                    }
                    pending @ WatchBatchOutcome::PublishedPending { .. } => {
                        if let Some(callback) = on_change {
                            callback();
                        }
                        return Ok(pending);
                    }
                    other => return Ok(other),
                }
            } else {
                mutation_lease = self.acquire_mutation_lease("watch_code_batch")?;
                if store.lookup_repo(r_uid)?.is_none() {
                    return Ok(WatchBatchOutcome::Unchanged);
                }
                if let Err(reason) = self.verified_registration(store, r_uid) {
                    return Ok(WatchBatchOutcome::Skipped { reason });
                }
                let io = crate::index::FileSystemIndexEpilogueIo;
                let publication = self.establish_graph_publication_with_io(store, &io)?;
                reject_recovered_publication(&publication)?;
                self.finalize_graph_publication_with_io(publication, &io)?;
            }
            // The source generation is already committed and finalized. Later
            // manifest evidence may fail, but must not suppress this event.
            if let Some(callback) = on_change {
                callback();
            }
            if last && let (Some(captured), Some(predecessor)) = (&manifest_capture, &predecessor) {
                let strict_reader = self.reader_for(repo_url)?.strict_enumeration();
                let verify = || {
                    let mut budget = 32 * 1024 * 1024;
                    crate::manifest::capture_manifest_inputs(
                        &strict_reader,
                        &mut budget,
                        Instant::now() + Duration::from_secs(60),
                    )
                };
                anyhow::ensure!(
                    *captured == verify()?,
                    "manifest inputs changed during startup replay"
                );
                let mut manifests = predecessor.clone();
                manifests.insert(r_uid.to_owned(), crate::manifest::parse_manifest(captured));
                let live: HashSet<_> = store
                    .list_repos(None)?
                    .into_iter()
                    .map(|repo| repo.uid)
                    .collect();
                anyhow::ensure!(
                    live == manifests.keys().cloned().collect(),
                    "repository inventory changed during startup manifest reconciliation"
                );
                anyhow::ensure!(
                    manifest_revision == crate::manifest::manifest_debt_revision(&self.db_path)?,
                    "manifest debt changed during startup replay"
                );
                crate::manifest::save_manifest_cache_for_db(&manifests, store, &self.db_path)?;
                anyhow::ensure!(
                    *captured == verify()?,
                    "manifest inputs changed during startup save"
                );
                anyhow::ensure!(
                    manifest_revision == crate::manifest::manifest_debt_revision(&self.db_path)?,
                    "manifest debt changed during startup save"
                );
                if manifest_revision.is_some() {
                    nestweaver_store::durable_sidecar::remove_file_durable_if_exists(
                        &crate::manifest::manifest_debt_path(&self.db_path),
                    )?;
                }
            }
            if last {
                nestweaver_store::durable_sidecar::remove_file_durable_if_exists(
                    &self.resolution_debt_path(r_uid),
                )?;
            }
            drop(mutation_lease);
            // Shutdown is checked before the next chunk.
        }
        Ok(WatchBatchOutcome::Published {
            files_processed: processed,
        })
    }

    fn resolution_debt_path(&self, r_uid: &str) -> PathBuf {
        watcher_resolution_debt_path(&self.db_path, r_uid)
    }

    fn save_resolution_debt(&self, r_uid: &str, replay: &[PathBuf]) -> anyhow::Result<()> {
        let path = self.resolution_debt_path(r_uid);
        let mut paths = match read_resolution_debt(&path)? {
            Some(bytes) => decode_resolution_debt(&bytes)?,
            None => Vec::new(),
        };
        paths.extend(
            replay
                .iter()
                .map(|path| {
                    path.strip_prefix(&self.repo_root)
                        .map(|relative| relative.to_string_lossy().into_owned())
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
        paths.sort();
        paths.dedup();
        nestweaver_store::durable_sidecar::atomic_replace_file(&path, |file| {
            serde_json::to_writer(file, &paths).map_err(std::io::Error::other)
        })?;
        Ok(())
    }

    fn save_published_spec_evidence(
        &self,
        r_uid: &str,
        inputs: &crate::index::FileMetaCache,
    ) -> anyhow::Result<()> {
        let path = crate::sidecar_path(&self.db_path, ".filemeta.json");
        let mut sidecar = crate::index::load_filemeta_sidecar(&path);
        let repo = sidecar.repos.entry(r_uid.to_owned()).or_default();
        repo.retain(|path, _| !crate::contracts::is_spec_file(path));
        repo.extend(
            inputs
                .iter()
                .map(|(path, entry)| (path.clone(), entry.clone())),
        );
        crate::index::save_filemeta_sidecar(&sidecar, &path)
    }

    /// nw-664: describe this repo's WHOLE debt — the `owed` replay when it
    /// failed with `error`, plus every source the drift could not read — in
    /// the status channel; nothing to describe clears it.
    fn record_debt(&self, owed: &[PathBuf], unreadable: &[(PathBuf, String)], error: Option<&str>) {
        let prefix = crate::index_md::WATCH_RECONCILIATION_PENDING_REASON;
        let mut entries: Vec<nestweaver_parser::SkippedFile> = Vec::new();
        if let Some(error) = error {
            let reason =
                format!("{prefix}: code watcher startup reconciliation failed; retrying ({error})");
            entries.extend(owed.iter().map(|path| {
                nestweaver_parser::SkippedFile::new(
                    path.to_string_lossy().into_owned(),
                    nestweaver_parser::SkipReasonCode::Other,
                    reason.clone(),
                )
            }));
        }
        entries.extend(unreadable.iter().map(|(path, error)| {
            nestweaver_parser::SkippedFile::new(
                path.to_string_lossy().into_owned(),
                nestweaver_parser::SkipReasonCode::ReadError,
                format!(
                    "{prefix}: code watcher could not read this source ({error}); the graph \
                     keeps its last indexed state, re-checked at the next watcher start"
                ),
            )
        }));
        entries.extend(self.unwatched_dirs.iter().map(|(dir, error)| {
            nestweaver_parser::SkippedFile::new(
                dir.to_string_lossy().into_owned(),
                nestweaver_parser::SkipReasonCode::ReadError,
                unwatched_dir_reason(error),
            )
        }));
        crate::index_md::record_code_reconciliation_debt(&self.db_path, &self.repo_root, entries);
    }

    /// nw-651 on Linux: adopt the subscription's current unwatchable
    /// directories — minus those the index ignores anyway (`SKIP_DIRS`,
    /// `[[repos]] exclude`, `.gitignore`: e.g. a container's database
    /// directory), which are no loss — and persist their rows when the set
    /// changed (or `force`), leaving the rest of the debt alone.
    fn sync_unwatched_dirs(&mut self, repo_url: &str, dirs: &[(PathBuf, String)], force: bool) {
        let reader = self.reader_for(repo_url).ok();
        let disclosable: Vec<(PathBuf, String)> = dirs
            .iter()
            .filter(|(dir, detail)| {
                if detail == crate::watch_tree::WATCH_LIMIT_DETAIL {
                    return true;
                }
                let Ok(rel) = dir.strip_prefix(&self.repo_root) else {
                    return true;
                };
                let excluded = reader
                    .as_ref()
                    .is_some_and(|reader| !reader.accepts_path(&rel.join("nestweaver-probe")));
                !excluded && !matches!(path_not_gitignored(&self.repo_root, rel), Ok(false))
            })
            .cloned()
            .collect();
        if !force && disclosable == self.unwatched_dirs {
            return;
        }
        for (dir, error) in disclosable
            .iter()
            .filter(|dir| !self.unwatched_dirs.contains(dir))
        {
            tracing::warn!(
                dir = %dir.display(),
                %error,
                "code watcher cannot watch this directory; edits beneath it are not seen live"
            );
        }
        self.unwatched_dirs = disclosable;
        let rows = self
            .unwatched_dirs
            .iter()
            .map(|(dir, error)| {
                nestweaver_parser::SkippedFile::new(
                    dir.to_string_lossy().into_owned(),
                    nestweaver_parser::SkipReasonCode::ReadError,
                    unwatched_dir_reason(error),
                )
            })
            .collect();
        crate::index_md::record_code_unwatched_dirs(&self.db_path, &self.repo_root, rows);
    }

    /// nw-664: after a successful replay, a replayed source that still exists
    /// but that the graph does not hold (unparsable, say) is remembered with
    /// its stamp so the next start does not replay it again until it changes;
    /// every other replayed path is forgotten.
    fn record_unindexable_after_replay(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
        replayed: &[PathBuf],
    ) {
        let graphed: HashSet<String> = match store.list_files_by_repo(r_uid) {
            Ok(files) => files.into_iter().map(|(_, path)| path).collect(),
            Err(error) => {
                tracing::warn!("nw-664: could not list graphed files after replay: {error}");
                return;
            }
        };
        let Ok(reader) = self.reader_for(repo_url) else {
            return;
        };
        let unindexable: Vec<(PathBuf, String)> = replayed
            .iter()
            .filter_map(|path| {
                let rel = path.strip_prefix(&self.repo_root).ok()?;
                if graphed.contains(&*rel.to_string_lossy())
                    || !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
                {
                    return None;
                }
                let (mtime_nanos, size_bytes) = reader.file_meta_nanos(rel).ok()??;
                Some((path.clone(), code_source_stamp(mtime_nanos, size_bytes)))
            })
            .collect();
        crate::index_md::record_code_unindexable_stamps(&self.db_path, replayed, &unindexable);
    }
}

// Do not admit a symlink in any component, including an ancestor replaced
// between events. Missing components are legitimate deletion candidates.
fn path_has_symlink(root: &Path, relative: &Path) -> anyhow::Result<bool> {
    let mut path = root.to_path_buf();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Ok(true);
        }
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(true),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect watched path {}", path.display()));
            }
        }
    }
    Ok(false)
}

/// nw-664: what the code watcher's startup reconciliation found.
#[derive(Debug, Default)]
struct CodeStartupDrift {
    /// Absolute paths to replay through the batch seam, sorted.
    replay: Vec<PathBuf>,
    /// The empty inventory was independently verified. Keep this reconciliation
    /// inline so the watcher publishes the verified deletion set itself.
    verified_empty: bool,
    spec_changed: bool,
    /// The current resolver inputs differ from the graph's proven inputs.
    resolver_config_changed: bool,
    /// Sources the walk could not read, with the error: disclosed, not
    /// replayed, and never treated as deleted.
    unreadable: Vec<(PathBuf, String)>,
    /// Ungraphed sources seen to be binary: remembered by stamp.
    unindexable: Vec<(PathBuf, String)>,
}

/// nw-664 review: nanosecond mtime plus size (the filemeta quick check), so
/// a restore within the same second is still seen as a change.
fn code_source_stamp(mtime_nanos: u64, size_bytes: u64) -> String {
    format!("{mtime_nanos}:{size_bytes}")
}

/// Why policy keeps the watched source `path` out of the graph, if it does.
///
/// nw-664: ONE predicate for the batch (which retracts a now-excluded file's
/// stale coverage) and the startup drift (which must not replay a file the
/// batch would only drop), so the two cannot disagree (CONTRIBUTING, sibling
/// gaps).
fn source_policy_exclusion(
    reader: &crate::content_reader::FilesystemReader,
    repo_root: &Path,
    path: &Path,
) -> anyhow::Result<Option<&'static str>> {
    let rel_path = path.strip_prefix(repo_root)?;
    Ok(if path_has_symlink(repo_root, rel_path)? {
        Some("symlink outside the admitted source tree")
    } else if !reader.accepts_path(rel_path) {
        Some("configured repository exclusion")
    } else if is_minified_or_bundled(path) {
        Some("minified/generated file policy")
    } else {
        None
    })
}

/// The paths queued so far, and the errors notify reported meanwhile (the
/// caller records or logs them; none of them ends startup).
fn drain_queued_events(
    rx: &std::sync::mpsc::Receiver<RawWatchResult>,
) -> (Vec<PathBuf>, Vec<notify::Error>) {
    let mut events = Vec::new();
    let mut errors = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(Ok(mut queued)) => events.append(&mut queued),
            Ok(Err(error)) => errors.push(error),
            Err(std::sync::mpsc::TryRecvError::Empty) => return (events, errors),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return (events, errors),
        }
    }
}

/// Decide the repo identity `(url, uid)` the watcher indexes under.
///
/// The watcher does incremental updates ONLY — it never cold-indexes — so it
/// must NEVER prune-and-empty an existing graph: unlike `nw index`, it cannot
/// repopulate, so a prune would leave the graph empty until individual files
/// happen to change (data loss on a watch-first start over a legacy DB).
///
/// Therefore, when this working tree already has a graph under its legacy
/// `file://` identity, ADOPT that identity — no git-origin read, no prune — so
/// incremental updates land on the existing graph. Adopting (rather than
/// minting a second origin uid) is also what avoids the duplicate-row problem
/// the re-identify logic was originally added to solve. Re-identification to
/// the git origin remote is correctly deferred to the next `nw index`, which
/// cold-indexes properly.
///
/// Only when NO existing repo row is found for this path (a genuinely fresh
/// watch) do we mint the git origin identity: prefer the origin remote when
/// configured, else the `file://` URL. Guard on `.git` at the watched root —
/// `git config` walks up to an enclosing repo, and watching a subdirectory
/// must not capture its parent repo's identity.
fn resolve_watch_identity(
    store: &GraphStore,
    instance_id: &str,
    repo_root: &Path,
) -> Result<(String, String), anyhow::Error> {
    let root_path = repo_root.display().to_string();
    let file_url = format!("file://{root_path}");
    let file_uid = nestweaver_schema::repo_uid(instance_id, &file_url);

    if store.lookup_repo(&file_uid)?.is_some() {
        // Existing legacy graph for this path: adopt it untouched.
        tracing::info!(
            uid = %file_uid,
            root_path = %root_path,
            "watched repo already indexed under its file:// identity; adopting it (re-identify deferred to next `nw index`)"
        );
        return Ok((file_url, file_uid));
    }

    // Fresh watch: mint the git origin identity when configured.
    let repo_url = if repo_root.join(".git").exists() {
        crate::bare_clone::read_origin_url(repo_root).unwrap_or_else(|_| file_url.clone())
    } else {
        file_url.clone()
    };
    let r_uid = nestweaver_schema::repo_uid(instance_id, &repo_url);
    crate::bare_clone::ensure_repo_root_matches_identity(store, &r_uid, repo_root)?;
    Ok((repo_url, r_uid))
}

/// Returns true if the file is a supported source language.
fn is_supported_source(path: &Path) -> bool {
    detect_language(path).is_some()
}

/// The debt row reason for a directory the code watcher cannot watch.
fn unwatched_dir_reason(error: &str) -> String {
    format!(
        "{}: {} ({error}); edits beneath it are not picked up live until it can be \
         watched again",
        crate::index_md::WATCH_RECONCILIATION_PENDING_REASON,
        crate::index_md::CODE_UNWATCHED_DIR_MARKER,
    )
}

/// The repo-relative directory whose ignore rules `rel` defines, when `rel`
/// is an ignore file the walk honours: a `.gitignore` or `.ignore` governs its
/// own directory, and `.git/info/exclude` the whole checkout. The global
/// excludes file lives outside the repository and is not watched.
fn ignore_rules_scope(rel: &Path) -> Option<&Path> {
    let name = rel.file_name()?;
    if name == ".gitignore" || name == ".ignore" {
        return rel.parent();
    }
    (rel == Path::new(".git/info/exclude")).then_some(Path::new(""))
}

pub(crate) fn watcher_resolution_debt_path(db_path: &Path, r_uid: &str) -> PathBuf {
    crate::sidecar_path(
        db_path,
        &format!(
            ".watch-code-resolution-{}.json",
            crate::hash::blake3_hex(r_uid)
        ),
    )
}

pub(crate) fn read_resolution_debt(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn decode_resolution_debt(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    let paths: Vec<String> = serde_json::from_slice(bytes)?;
    for path in &paths {
        let relative = Path::new(path);
        anyhow::ensure!(
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_))),
            "invalid watcher resolution debt path"
        );
    }
    Ok(paths)
}

// An index may be inside the watched directory. Its own writes and the
// queue's SQLite WAL must not enqueue another job.
fn is_graph_artifact(db: &Path, path: &Path) -> bool {
    let Some(parent) = db.parent() else {
        return false;
    };
    let Some(db_name) = db.file_name() else {
        return false;
    };
    let Some(entry) = path
        .strip_prefix(parent)
        .ok()
        .and_then(|rel| rel.iter().next())
    else {
        return false;
    };
    entry
        .as_encoded_bytes()
        .strip_prefix(db_name.as_encoded_bytes())
        .is_some_and(|suffix| {
            suffix.is_empty() || suffix.starts_with(b".") || suffix.starts_with(b"-")
        })
}

fn is_watcher_input(path: &Path) -> bool {
    is_supported_source(path) || crate::contracts::is_spec_file(&path.to_string_lossy())
}

/// True when `path` is git metadata rather than source.
///
/// That is the checkout's `.git` directory, or — for a linked worktree — a
/// file under the git dir or common dir from `git rev-parse`. A commit that
/// changes no source file still writes those paths, and that is the only
/// signal the watcher gets. Every other file there stays out of the source
/// batch.
fn is_dot_git_metadata(repo_root: &Path, external_git_dirs: &[PathBuf], path: &Path) -> bool {
    repo_dot_git_suffix(repo_root, path).is_some()
        || external_git_dirs.iter().any(|dir| path.starts_with(dir))
}

/// True when `path` is `HEAD` or a ref update that can move HEAD.
/// Object and index writes are ignored: they do not by themselves mean the
/// commit the graph should record has changed.
///
/// `external_git_dirs` are absolute git dirs and common dirs that sit outside
/// the checkout. The same HEAD, refs, packed-refs, and reflog names count
/// there as they do under an in-root `.git`.
fn git_head_or_refs_event(repo_root: &Path, external_git_dirs: &[PathBuf], path: &Path) -> bool {
    if let Some(relative) = repo_dot_git_suffix(repo_root, path)
        && is_head_or_refs_inside_git_dir(relative)
    {
        return true;
    }
    external_git_dirs.iter().any(|dir| {
        path.strip_prefix(dir)
            .is_ok_and(is_head_or_refs_inside_git_dir)
    })
}

/// Path inside the checkout's `.git`, or `Some` of an empty path when `path`
/// is `.git` itself. `None` when `path` is not that directory.
fn repo_dot_git_suffix<'a>(repo_root: &Path, path: &'a Path) -> Option<&'a Path> {
    let relative = path.strip_prefix(repo_root).ok()?;
    let mut parts = relative.components();
    match parts.next() {
        Some(std::path::Component::Normal(name)) if name == ".git" => Some(parts.as_path()),
        _ => None,
    }
}

fn is_head_or_refs_inside_git_dir(relative: &Path) -> bool {
    let mut parts = relative.components();
    match parts.next() {
        Some(std::path::Component::Normal(name)) if name == "HEAD" => parts.next().is_none(),
        Some(std::path::Component::Normal(name)) if name == "packed-refs" => parts.next().is_none(),
        // Remote-tracking refs move on fetch without moving this worktree's
        // HEAD. A shared common dir would otherwise wake every linked
        // worktree's watcher.
        Some(std::path::Component::Normal(name)) if name == "refs" => {
            matches!(parts.next(), Some(std::path::Component::Normal(kind)) if kind == "heads")
        }
        Some(std::path::Component::Normal(name)) if name == "logs" => match parts.next() {
            Some(std::path::Component::Normal(inner)) if inner == "HEAD" => parts.next().is_none(),
            Some(std::path::Component::Normal(inner)) if inner == "refs" => matches!(
                parts.next(),
                Some(std::path::Component::Normal(kind)) if kind == "heads"
            ),
            _ => false,
        },
        _ => false,
    }
}

/// Absolute `--git-dir` and `--git-common-dir` paths that sit outside `repo_root`.
///
/// An in-root `.git` directory is already covered by the checkout watch.
/// A linked worktree's git dir and common dir are not.
fn external_git_metadata_dirs(repo_root: &Path) -> Vec<PathBuf> {
    let canonical_root =
        std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut dirs = Vec::new();
    for flag in ["--git-dir", "--git-common-dir"] {
        let Some(dir) = rev_parse_absolute_dir(repo_root, flag) else {
            continue;
        };
        if dir.starts_with(&canonical_root) || dirs.iter().any(|seen| seen == &dir) {
            continue;
        }
        dirs.push(dir);
    }
    dirs
}

fn rev_parse_absolute_dir(repo_root: &Path, flag: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut command = crate::git_cmd::git_for_registered_checkout(repo_root);
    command.args(["rev-parse", "--path-format=absolute", flag]);
    let output = crate::git_cmd::run_git_with_timeout(command, Duration::from_secs(15)).ok()?;
    if !output.status.success() {
        return None;
    }
    // Strip Git's terminator and keep whitespace inside the path.
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(
        output.stdout.strip_suffix(b"\n")?,
    ));
    path.is_absolute()
        .then(|| std::fs::canonicalize(&path).unwrap_or(path))
}

/// Subscribe to git metadata directories the checkout watch does not cover.
/// A directory nested under one already watched is skipped: the recursive
/// parent watch delivers its events, and classification still names it.
fn watch_external_git_metadata(watcher: &mut impl notify::Watcher, dirs: &[PathBuf]) {
    for dir in dirs {
        if dirs
            .iter()
            .any(|other| other != dir && dir.starts_with(other))
        {
            continue;
        }
        if let Err(error) = watcher.watch(dir, notify::RecursiveMode::Recursive) {
            tracing::warn!(
                %error,
                dir = %dir.display(),
                "code watcher could not watch the git directory outside the worktree"
            );
        }
    }
}

impl CodeWatcher {
    /// Record HEAD in `indexed_sha` when the watcher has applied that tree.
    ///
    /// nw-808. Watcher batches never used to advance `indexed_sha`, and a
    /// commit with no source change never started a batch, because `.git` is
    /// skipped. `stale-check` then compared that stale SHA to HEAD.
    ///
    /// Update only when git status shows no modified or untracked indexable
    /// source, the graph matches the worktree, and no resolution or
    /// reconciliation debt is pending. A dirty worktree's graph holds
    /// content HEAD does not, so it must stay behind. Debt means the graph
    /// has not caught the tree yet. A clean status can still hide a committed
    /// source the graph lacks; advancing then makes a later incremental index
    /// treat `indexed_sha == HEAD` as an empty range and leave that file out.
    /// Leave the SHA behind until the graph-versus-worktree check passes.
    ///
    /// Filemeta is not rewritten. Incremental indexing treats
    /// `indexed_sha == HEAD` as an empty commit range and skips the diff.
    /// That is the right short-circuit once the clean tree and a settled
    /// watcher already match HEAD. Writing filemeta here would pretend a
    /// full index had refreshed the stat cache. Startup drift still hashes
    /// the graph when that cache is stale, so a later full index re-reads a
    /// file whose stat moved.
    /// Record HEAD, and report whether shutdown refused the write.
    ///
    /// `Ok(true)` means the watcher should exit. Other failures are logged
    /// and the previous SHA is left in place.
    fn record_applied_head_quietly(
        &self,
        store: &GraphStore,
        r_uid: &str,
        retry_pending: bool,
        when: &'static str,
    ) -> anyhow::Result<bool> {
        match self.record_applied_head(store, r_uid, retry_pending) {
            Ok(()) => Ok(false),
            Err(error) if error.downcast_ref::<WatchMutationRefused>().is_some() => {
                tracing::info!("CodeWatcher HEAD record refused during shutdown; exiting");
                Ok(true)
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    when,
                    "code watcher left indexed_sha unchanged"
                );
                Ok(false)
            }
        }
    }

    fn record_applied_head(
        &self,
        store: &GraphStore,
        r_uid: &str,
        retry_pending: bool,
    ) -> anyhow::Result<()> {
        if self.applied_head_blocked(r_uid, retry_pending) {
            return Ok(());
        }
        if !self.repo_root.join(".git").exists() {
            return Ok(());
        }
        let Some(repo) = store.lookup_repo(r_uid)? else {
            return Ok(());
        };
        let head = match crate::git_diff::resolve_registered_commit_ref(&self.repo_root, "HEAD") {
            Ok(head) if crate::repo_head::is_full_sha(&head) => head,
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::debug!(%error, "code watcher has no HEAD sha to record");
                return Ok(());
            }
        };
        if head == repo.indexed_sha {
            return Ok(());
        }
        // Status and the drift walk stay outside the write lease. They can
        // take the full git-status budget on a large tree; holding the lease
        // across that stalls every other writer.
        let observed_generation = store.graph_generation();
        let hashes_before: std::collections::BTreeMap<_, _> = store
            .list_file_hashes_by_repo(r_uid)
            .context("list indexed files before recording HEAD")?
            .into_iter()
            .collect();
        let reader = self.reader_for(&repo.url)?;
        match self.indexable_worktree_drift(&reader) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    "code watcher did not record HEAD; git status failed"
                );
                return Ok(());
            }
        }
        match self.graph_matches_worktree(store, r_uid, &repo.url) {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(
                    repo = %r_uid,
                    "code watcher left indexed_sha behind; graph does not match the worktree"
                );
                return Ok(());
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "code watcher did not record HEAD; graph-versus-worktree check failed"
                );
                return Ok(());
            }
        }
        let _lease = self.acquire_mutation_lease("watch_code_sha")?;
        let Some(repo) = store.lookup_repo(r_uid)? else {
            return Ok(());
        };
        let verified_head = match self.verified_registration(store, r_uid)? {
            Some(crate::repo_head::RegisteredRoot::Local { head: Some(head) }) => head,
            _ => return Ok(()),
        };
        if verified_head != head {
            return Ok(());
        }
        if repo.indexed_sha == head {
            return Ok(());
        }
        let hashes_after: std::collections::BTreeMap<_, _> = store
            .list_file_hashes_by_repo(r_uid)
            .context("list indexed files before recording HEAD")?
            .into_iter()
            .collect();
        if store.graph_generation() != observed_generation || hashes_after != hashes_before {
            tracing::info!(
                repo = %r_uid,
                "code watcher left indexed_sha unchanged; the graph changed during the HEAD check"
            );
            return Ok(());
        }
        store
            .update_repo_sha(r_uid, &head)
            .context("update_repo_sha")?;
        tracing::info!(repo = %r_uid, sha = %head, "recorded indexed_sha at applied HEAD");
        Ok(())
    }

    fn applied_head_blocked(&self, r_uid: &str, retry_pending: bool) -> bool {
        if retry_pending || self.resolution_debt_path(r_uid).exists() {
            return true;
        }
        if !self
            .committed_replay_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            return true;
        }
        let owed = crate::index_md::load_skipped_notes_sidecar(&self.db_path)
            .reconciliation_pending
            .remove(&crate::index_md::code_watch_key(&self.repo_root));
        owed.is_some_and(|rows| !rows.is_empty())
    }

    /// `Ok(true)` when the graph already holds the worktree the watcher would
    /// apply: startup drift has nothing to replay, no source it could not
    /// read, and no spec or resolver configuration change. A source missing from the graph
    /// is replay, so HEAD stays behind until that file is present.
    fn graph_matches_worktree(
        &self,
        store: &GraphStore,
        r_uid: &str,
        repo_url: &str,
    ) -> anyhow::Result<bool> {
        let drift = self.startup_drift(store, r_uid, repo_url)?;
        Ok(drift.replay.is_empty()
            && drift.unreadable.is_empty()
            && !drift.spec_changed
            && !drift.resolver_config_changed)
    }

    /// `Ok(true)` when git status reports a modified or untracked source the
    /// indexer would admit. Non-source dirt (a dirty README) does not count.
    fn indexable_worktree_drift(
        &self,
        reader: &crate::content_reader::FilesystemReader,
    ) -> anyhow::Result<bool> {
        // `status` hashes stat-dirty files through the repository's clean
        // filter. Disable those programs using the watched checkout's config.
        let mut command = crate::git_cmd::git_for_registered_worktree(&self.repo_root)
            .context("git status for watcher HEAD record")?;
        command.args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            crate::git_cmd::IGNORE_SUBMODULE_WORKTREES,
        ]);
        let output = crate::git_cmd::run_git_with_timeout(command, Duration::from_secs(15))
            .context("git status for watcher HEAD record")?;
        if !output.status.success() {
            anyhow::bail!(
                "git status failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        porcelain_has_indexable_source(&output.stdout, reader)
    }
}

fn porcelain_has_indexable_source(
    bytes: &[u8],
    reader: &crate::content_reader::FilesystemReader,
) -> anyhow::Result<bool> {
    let mut rest = bytes;
    while !rest.is_empty() {
        if rest.len() < 4 || rest[2] != b' ' {
            anyhow::bail!("git status porcelain entry is truncated");
        }
        let renamed = matches!(rest[0], b'R' | b'C') || matches!(rest[1], b'R' | b'C');
        let (path, next) = split_nul(&rest[3..])?;
        rest = next;
        if status_path_is_indexable(reader, path) {
            return Ok(true);
        }
        if renamed {
            let (prior, next) = split_nul(rest)?;
            rest = next;
            if status_path_is_indexable(reader, prior) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn split_nul(bytes: &[u8]) -> anyhow::Result<(&str, &[u8])> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .context("git status entry is missing its NUL terminator")?;
    let path = std::str::from_utf8(&bytes[..end]).context("git status path is not utf-8")?;
    Ok((path, &bytes[end + 1..]))
}

fn status_path_is_indexable(reader: &crate::content_reader::FilesystemReader, path: &str) -> bool {
    let relative = Path::new(path);
    reader.accepts_path(relative)
        && (is_supported_source(relative) || crate::contracts::is_spec_file(path))
}

/// Prove absence by enumerating readable parents without following symlinks.
/// Reuse each directory's entries within a single reconciliation attempt.
fn verified_missing_path(
    root: &Path,
    relative: &Path,
    inventories: &mut HashMap<PathBuf, Option<HashSet<std::ffi::OsString>>>,
) -> bool {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        let entries = inventories.entry(current.clone()).or_insert_with(|| {
            std::fs::read_dir(&current)
                .ok()?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<HashSet<_>>>()
                .ok()
        });
        let Some(entries) = entries else {
            return false;
        };
        if !entries.contains(name) {
            return true;
        }
        let next = current.join(name);
        let Ok(metadata) = std::fs::symlink_metadata(&next) else {
            return false;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return false;
        }
        current = next;
    }
    false
}

/// The `candidates` (repo-relative files) that `FilesystemReader`'s walk would
/// not enumerate because of `.gitignore`, `.ignore`, `info/exclude` or global
/// excludes. Uses the walker's own configuration, descending only into the
/// candidates' ancestor directories, so one batch costs one shallow walk.
///
/// A candidate below a directory the walk cannot read gets no verdict: those
/// paths are disclosed by indexing, and dropping their coverage here would
/// disagree with it. Other candidates in the batch are still decided.
fn sources_hidden_from_walk<'a>(
    repo_root: &Path,
    candidates: impl IntoIterator<Item = &'a Path>,
) -> HashSet<PathBuf> {
    let wanted: HashSet<PathBuf> = candidates.into_iter().map(Path::to_path_buf).collect();
    if wanted.is_empty() {
        return HashSet::new();
    }
    let ancestors: HashSet<PathBuf> = wanted
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();
    let root = repo_root.to_path_buf();
    let visit = wanted.clone();
    let mut seen = HashSet::new();
    for entry in ignore::WalkBuilder::new(repo_root)
        // Global excludes are anchored at the worktree top, as git does (the
        // `ignore` crate would otherwise anchor them at the process CWD).
        .current_dir(repo_root)
        .follow_links(false)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(move |entry| {
            entry.path().strip_prefix(&root).is_ok_and(|rel| {
                rel.as_os_str().is_empty() || ancestors.contains(rel) || visit.contains(rel)
            })
        })
        .build()
    {
        let Ok(entry) = entry else {
            continue;
        };
        if let Ok(rel) = entry.path().strip_prefix(repo_root) {
            seen.insert(rel.to_path_buf());
        }
    }
    wanted
        .difference(&seen)
        .filter(|path| {
            path.ancestors()
                .skip(1)
                .all(|dir| std::fs::read_dir(repo_root.join(dir)).is_ok())
        })
        .cloned()
        .collect()
}

/// Whether `relative` escapes the repository's gitignore rules, regardless of
/// whether Git tracks it (`check-ignore --no-index`), as the walk decides.
fn path_not_gitignored(root: &Path, relative: &Path) -> anyhow::Result<bool> {
    if !root.join(".git").exists() {
        return Ok(true);
    }
    let mut command = crate::git_cmd::git_for_registered_checkout(root);
    command
        .args(["check-ignore", "--no-index", "--quiet", "--"])
        .arg(relative);
    let result = crate::git_cmd::run_git_with_timeout(command, Duration::from_secs(5))?;
    match result.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => anyhow::bail!(
            "cannot determine gitignore eligibility: {}",
            String::from_utf8_lossy(&result.stderr)
        ),
    }
}

/// nw-601. A watched source whose parse tree has errors and yields no
/// symbols ([`nestweaver_parser::ParsedFile::unparsable_skip`]). Typed so the
/// batch can treat it as a policy skip, exactly like `SourceTooLarge`.
#[derive(Debug, thiserror::Error)]
#[error("unparsable source {}: {}", .0.path, .0.reason)]
struct UnparsableSource(nestweaver_parser::SkippedFile);

struct PreparedCodeFile {
    rel_path: String,
    file: nestweaver_schema::File,
    symbols: Vec<nestweaver_schema::Symbol>,
    file_symbol_edges: Vec<(String, String)>,
    raw_symbols: Vec<nestweaver_parser::RawSymbol>,
    raw_references: Vec<nestweaver_parser::RawReference>,
    type_bindings: Vec<nestweaver_parser::AstTypeBinding>,
    partial_parse_reason: Option<String>,
    /// The exact snapshot parsed, for the batch resolution's type
    /// environments (never re-read after the batch is frozen).
    source: String,
}

/// Read, parse, resolve, and annotate a watched source before publication.
/// The returned object owns every row needed by the transaction, eliminating
/// the read/delete/re-read race that could otherwise erase a transiently
/// malformed half-save.
fn prepare_code_file(
    reader: &dyn crate::content_reader::ContentReader,
    rel_path: &Path,
    r_uid: &str,
    repo_url: &str,
) -> Result<PreparedCodeFile, anyhow::Error> {
    use nestweaver_parser::parse_source;
    use nestweaver_schema::{File, Symbol, file_uid};

    let abs_path = reader.root().join(rel_path);
    let rel_str = rel_path.to_string_lossy().into_owned();

    let source = reader
        .read_file(rel_path)
        .with_context(|| format!("read watched source {}", abs_path.display()))?;
    let parsed = parse_source(&abs_path, &source)
        .with_context(|| format!("parse watched source {}", abs_path.display()))?;
    // nw-601: the same predicate the full and incremental index routes call,
    // routed through the batch's policy-skip arm so the stale coverage is
    // dropped rather than republished as an empty File node.
    if let Some(skipped) = parsed.unparsable_skip(rel_str.clone()) {
        return Err(UnparsableSource(skipped).into());
    }

    let content_hash = crate::hash::blake3_hex(&source);
    let f_uid = file_uid(r_uid, &rel_str);

    let file = File {
        uid: f_uid.clone(),
        path: rel_str.clone(),
        repo_uid: r_uid.to_string(),
        content_hash,
    };
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut file_sym_pairs: Vec<(String, String)> = Vec::new();

    // F2.0: populate framework_hint on re-indexed symbols too, so hints
    // survive incremental watcher updates (matching the full-index path).
    let mut hint_by_index: std::collections::HashMap<usize, nestweaver_schema::FrameworkHint> =
        std::collections::HashMap::new();
    if let Some(lang) = nestweaver_parser::detect_language(&abs_path)
        && let Some(lang_str) = crate::contracts::framework_language_str(lang)
    {
        for (sym_idx, hint) in
            nestweaver_parser::detect_frameworks(&parsed.symbols, &rel_str, lang_str)
        {
            hint_by_index.insert(sym_idx, hint);
        }
        // NestJS `@Controller` lives above the class and is not in the parsed
        // signature; recover it from source (mirrors the full-index path).
        if matches!(
            lang,
            nestweaver_schema::Language::TypeScript | nestweaver_schema::Language::JavaScript
        ) {
            let class_starts: Vec<(usize, u32)> = parsed
                .symbols
                .iter()
                .enumerate()
                .filter(|(_, s)| s.kind == nestweaver_schema::SymbolKind::Class)
                .map(|(i, s)| (i, s.start_line))
                .collect();
            if let Some(ctrl_idx) =
                crate::contracts::detect_nestjs_controller_index(&source, &class_starts)
            {
                hint_by_index
                    .entry(ctrl_idx)
                    .or_insert_with(|| nestweaver_schema::FrameworkHint {
                        framework: "nestjs".into(),
                        role: "controller".into(),
                    });
            }
        }
    }

    for (sym_idx, raw_sym) in parsed.symbols.iter().enumerate() {
        let s_uid = raw_sym.uid(r_uid, &rel_str);
        let sym = Symbol {
            uid: s_uid.clone(),
            name: raw_sym.name.clone(),
            kind: raw_sym.kind,
            repo_uid: r_uid.to_string(),
            file_path: rel_str.clone(),
            start_line: raw_sym.start_line,
            end_line: raw_sym.end_line,
            signature: raw_sym.signature.clone(),
            summary: None,
            content_hash: raw_sym.content_hash.clone(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: raw_sym.is_entry_point,
            entry_point_kind: raw_sym.entry_point_kind,
            visibility: raw_sym.visibility,
            type_info: raw_sym.type_info.clone(),
            framework_hint: hint_by_index.remove(&sym_idx),
            canonical_id: Some(raw_sym.canonical_id(repo_url, &rel_str)),
        };
        symbols.push(sym);
        file_sym_pairs.push((f_uid.clone(), s_uid));
    }

    // Edges, intra-file ones included, come from the batch resolution
    // (`prepare_watcher_batch_resolution`), which sees every file of the
    // repository as an index does.
    Ok(PreparedCodeFile {
        rel_path: rel_str,
        file,
        symbols,
        file_symbol_edges: file_sym_pairs,
        raw_symbols: parsed.symbols,
        raw_references: parsed.references,
        type_bindings: parsed.type_bindings,
        partial_parse_reason: parsed.partial_parse_reason,
        source,
    })
}

/// Apply one prepared file, returning `(symbols_inserted, deleted_symbol_uids)`.
///
/// nw-204: the delete list matters as much as the insert count here. This is
/// the watcher's per-save path, so it is the single most frequent producer of
/// orphaned embedding vectors in a long-lived brain — every save that removes
/// or renames a symbol leaves one behind. The list is RAW (a re-index rewrites
/// most symbols under their original UIDs); the post-commit liveness filter in
/// `GraphStore::tombstone_deleted_symbol_embeddings` decides what is actually
/// dead.
fn apply_prepared_code_file(
    txn: &nestweaver_store::DbConnection<'_>,
    r_uid: &str,
    prepared: &PreparedCodeFile,
) -> Result<(usize, Vec<String>), anyhow::Error> {
    let deleted_symbol_uids =
        nestweaver_store::GraphStore::delete_symbols_in_file_on(txn, r_uid, &prepared.rel_path)?;
    let old_file_uid = nestweaver_schema::file_uid(r_uid, &prepared.rel_path);
    nestweaver_store::GraphStore::delete_file_node_on(txn, &old_file_uid)?;
    nestweaver_store::GraphStore::insert_file_on(txn, &prepared.file)?;
    nestweaver_store::GraphStore::insert_repo_file_edge_on(txn, r_uid, &prepared.file.uid)?;
    nestweaver_store::GraphStore::batch_insert_symbols_on(txn, &prepared.symbols)?;
    let file_symbol_edges: Vec<(&str, &str)> = prepared
        .file_symbol_edges
        .iter()
        .map(|(file, symbol)| (file.as_str(), symbol.as_str()))
        .collect();
    nestweaver_store::GraphStore::batch_insert_file_symbol_edges_on(txn, &file_symbol_edges)?;
    Ok((prepared.symbols.len(), deleted_symbol_uids))
}

/// The parse cache a code watcher batch resolves against: one per database
/// for every watcher in the process, caught up per batch with
/// [`crate::parsed_cache::ParsedCache::refresh`] (only the log records added
/// since, or a reload once an index replaced the base) instead of
/// deserializing the whole sidecar on every save.
fn shared_parsed_cache(path: &Path) -> Arc<std::sync::Mutex<crate::parsed_cache::ParsedCache>> {
    type Caches =
        std::collections::HashMap<PathBuf, Arc<std::sync::Mutex<crate::parsed_cache::ParsedCache>>>;
    static CACHES: std::sync::LazyLock<std::sync::Mutex<Caches>> =
        std::sync::LazyLock::new(Default::default);
    CACHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(path.to_path_buf())
        .or_insert_with(|| {
            Arc::new(std::sync::Mutex::new(
                crate::parsed_cache::ParsedCache::empty(),
            ))
        })
        .clone()
}

fn reject_recovered_publication(
    publication: &nestweaver_store::IndexPublicationLease<'_>,
) -> Result<(), anyhow::Error> {
    if publication.is_recovered() {
        anyhow::bail!(
            "code watcher found an incomplete prior index publication; refusing to retire unknown dirty state (repair with `nestweaver index --force`)"
        );
    }
    Ok(())
}

/// Counts the work one batch expansion does, so a test can show it stays
/// linear in the batch rather than timing it.
#[cfg(test)]
mod expansion_witness {
    use std::cell::Cell;
    thread_local! {
        static WALKS: Cell<usize> = const { Cell::new(0) };
        static PROBES: Cell<usize> = const { Cell::new(0) };
    }
    pub(super) fn walk() {
        WALKS.with(|walks| walks.set(walks.get() + 1));
    }
    pub(super) fn probe() {
        PROBES.with(|probes| probes.set(probes.get() + 1));
    }
    /// (subtree walks, root-containment probes) since the last reset.
    pub(super) fn take() -> (usize, usize) {
        (
            WALKS.with(|walks| walks.replace(0)),
            PROBES.with(|probes| probes.replace(0)),
        )
    }
}

#[cfg(test)]
mod known_spec_guard_witness {
    use std::cell::RefCell;
    thread_local! {
        static COUNTS: RefCell<std::collections::HashMap<String, (usize, usize)>> = RefCell::new(std::collections::HashMap::new());
    }
    pub(super) fn record(path: &str, read: bool) {
        COUNTS.with(|counts| {
            let mut counts = counts.borrow_mut();
            let row = counts.entry(path.to_owned()).or_default();
            if read {
                row.1 += 1;
            } else {
                row.0 += 1;
            }
        });
    }
    pub(super) fn reset() {
        COUNTS.with(|counts| counts.borrow_mut().clear());
    }
    pub(super) fn counts(path: &str) -> (usize, usize) {
        COUNTS.with(|counts| counts.borrow().get(path).copied().unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    mod startup_config_tests {
        include!("watch_code_startup_config_tests.rs");
    }

    struct EditSpecAfterCommitIo {
        spec: PathBuf,
    }
    impl crate::index::IndexEpilogueIo for EditSpecAfterCommitIo {
        fn establish_marker(&self, path: &Path) -> anyhow::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.establish_marker(path)
        }
        fn clear_marker(&self, path: &Path) -> anyhow::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.clear_marker(path)?;
            std::fs::write(
                &self.spec,
                "openapi: 3.0.0\ninfo: { title: t, version: '1' }\npaths:\n  /after-commit:\n    post:\n      responses: { '200': { description: ok } }\n",
            )?;
            Ok(())
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.remove_file(path)
        }
        fn rename_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.rename_file(from, to)
        }
        fn save_generation(
            &self,
            store: &GraphStore,
            path: &Path,
            generation: u64,
        ) -> anyhow::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.save_generation(store, path, generation)
        }
        fn compute_pagerank(
            &self,
            lease: &nestweaver_store::IndexPublicationLease<'_>,
            scope: &nestweaver_store::GraphScope,
        ) -> anyhow::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.compute_pagerank(lease, scope)
        }
        fn save_pagerank(
            &self,
            lease: &nestweaver_store::IndexPublicationLease<'_>,
            path: &Path,
        ) -> anyhow::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.save_pagerank(lease, path)
        }
    }

    /// The watcher's `git status` never runs a repository's clean filters.
    #[test]
    fn worktree_drift_status_runs_no_repository_attribute_programs() {
        let repo = crate::git_cmd::hostile_repo::hostile_repo();
        let dir = tempfile::tempdir().unwrap();
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), repo.path(), "test");
        let reader = watcher.reader_for("file:///hostile").unwrap();
        assert!(watcher.indexable_worktree_drift(&reader).unwrap());
        assert_eq!(repo.ran(), Vec::<String>::new());
    }

    #[test]
    fn postcommit_spec_race_notifies_publication_and_remains_recoverable() {
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, repo_url, root) = index_contract_fixture(&dir);
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let controller = root.join("ItemsController.java");
        std::fs::write(&controller, "@RestController\n@RequestMapping(\"/v1/items\")\npublic class ItemsController { @GetMapping public void committedEdit() {} }\n").unwrap();
        let before = store.graph_generation();
        let notifications = std::sync::atomic::AtomicUsize::new(0);
        let result = watcher.process_batch_and_notify(
            &store,
            &uid,
            &repo_url,
            std::slice::from_ref(&controller),
            &EditSpecAfterCommitIo {
                spec: root.join("openapi.yaml"),
            },
            Some(&|| {
                notifications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        assert!(
            store.graph_generation() > before,
            "fixture must race after actual commit"
        );
        assert!(!store.is_index_publication_dirty());
        assert!(repo_symbol_names(&store, &uid).contains("committedEdit"));
        assert!(
            result.is_ok(),
            "postcommit input race must not terminate the live batch: {result:?}"
        );
        assert_eq!(
            notifications.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "clean committed graph gets exactly one event even while evidence repair is owed"
        );
        assert!(
            watcher
                .startup_drift(&store, &uid, &repo_url)
                .unwrap()
                .spec_changed,
            "fresh spec remains owed rather than falsely stamped current"
        );
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .list_contracts(Some(&uid))
                .unwrap()
                .iter()
                .any(|c| c.uid.ends_with(":http:POST:/after-commit"))
        );
        std::fs::write(
            &controller,
            "public class ItemsController { public void nextEdit() {} }\n",
        )
        .unwrap();
        let next = watcher
            .process_batch_and_notify(
                &store,
                &uid,
                &repo_url,
                &[controller],
                &crate::index::FileSystemIndexEpilogueIo,
                None,
            )
            .unwrap();
        assert!(matches!(next, WatchBatchOutcome::Published { .. }));
        assert!(repo_symbol_names(&store, &uid).contains("nextEdit"));
    }
    use super::*;

    struct FailingGenerationPublicationIo;

    impl crate::index::IndexEpilogueIo for FailingGenerationPublicationIo {
        fn establish_marker(&self, path: &Path) -> Result<(), anyhow::Error> {
            crate::index::FileSystemIndexEpilogueIo.establish_marker(path)
        }

        fn clear_marker(&self, path: &Path) -> Result<(), anyhow::Error> {
            crate::index::FileSystemIndexEpilogueIo.clear_marker(path)
        }

        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.remove_file(path)
        }

        fn rename_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            crate::index::FileSystemIndexEpilogueIo.rename_file(from, to)
        }

        fn save_generation(
            &self,
            _store: &GraphStore,
            _path: &Path,
            _generation: u64,
        ) -> Result<(), anyhow::Error> {
            anyhow::bail!("injected watcher generation save failure")
        }

        fn compute_pagerank(
            &self,
            lease: &nestweaver_store::IndexPublicationLease<'_>,
            scope: &GraphScope,
        ) -> Result<(), anyhow::Error> {
            crate::index::FileSystemIndexEpilogueIo.compute_pagerank(lease, scope)
        }

        fn save_pagerank(
            &self,
            lease: &nestweaver_store::IndexPublicationLease<'_>,
            path: &Path,
        ) -> Result<(), anyhow::Error> {
            crate::index::FileSystemIndexEpilogueIo.save_pagerank(lease, path)
        }
    }

    /// nw-678: a code-watcher batch replaces the saved file's symbols
    /// (DETACH DELETE, then insert) and used to drop their project
    /// membership with them. Membership is the repo now.
    #[test]
    fn project_code_membership_survives_a_watcher_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (store, db, repo, project, repo_url) =
            crate::project::one_repo_project_fixture(dir.path(), "\"alpha\"");
        let members = |store: &GraphStore| {
            store
                .list_project_symbol_uids_by_pagerank(&project, 50, None, None)
                .unwrap()
        };
        assert_eq!(members(&store).len(), 2, "precondition");
        let file = repo.join("src/lib.rs");
        std::fs::write(
            &file,
            "// shifted\npub fn alpha_one() -> i32 { 1 }\npub fn alpha_two() -> i32 { 2 }\n",
        )
        .unwrap();
        let root = std::fs::canonicalize(&repo).unwrap();
        let watcher = CodeWatcher::new(&db, &root, "default");
        let r_uid = nestweaver_schema::repo_uid("default", &repo_url);
        watcher
            .process_batch_with_io(
                &store,
                &r_uid,
                &repo_url,
                &[root.join("src/lib.rs")],
                &crate::index::FileSystemIndexEpilogueIo,
            )
            .unwrap();
        assert_eq!(members(&store).len(), 2);
    }

    #[test]
    fn code_watcher_finalization_retains_note_ranks_after_last_code_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let db = dir.path().join("graph.lbug");
        let store = GraphStore::create(&db).unwrap();
        store
            .insert_note(&nestweaver_schema::Note {
                uid: "note:survivor".into(),
                vault_uid: "vlt:test".into(),
                file_path: "survivor.md".into(),
                title: "Survivor".into(),
                note_kind: nestweaver_schema::NoteKind::General,
                word_count: 1,
                content_hash: "h".into(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        let watcher = CodeWatcher::new(&db, &repo, "test");
        let publication = watcher
            .establish_graph_publication_with_io(&store, &crate::index::FileSystemIndexEpilogueIo)
            .unwrap();
        watcher
            .finalize_graph_publication_with_io(
                publication,
                &crate::index::FileSystemIndexEpilogueIo,
            )
            .unwrap();
        assert_eq!(
            store.pagerank_scores().unwrap().get("note:survivor"),
            Some(&1.0)
        );
        drop(store);
        let store = GraphStore::open(&db).unwrap();
        let fingerprint = nestweaver_store::ranking::pagerank_algorithm_fingerprint(
            0.85,
            20,
            &GraphScope::unified(),
        );
        store
            .load_pagerank_cache_expecting(
                &crate::sidecar_path(&db, ".pagerank.json"),
                Some(&fingerprint),
            )
            .unwrap();
        assert_eq!(
            store.pagerank_scores().unwrap().get("note:survivor"),
            Some(&1.0)
        );
    }

    #[test]
    fn watcher_generation_failure_keeps_reopen_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        std::fs::create_dir(&repo_root).unwrap();
        let db_path = dir.path().join("test.lbug");
        let generation_path = crate::sidecar_path(&db_path, ".generation");
        let pagerank_path = crate::sidecar_path(&db_path, ".pagerank.json");
        let marker_path = crate::sidecar_path(&db_path, ".index-dirty");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.bump_graph_generation();
        store.save_graph_generation(&generation_path).unwrap();
        let stale_generation = store.graph_generation();
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        store.save_pagerank_cache(&pagerank_path).unwrap();
        store.load_pagerank_cache(&pagerank_path).unwrap();
        let watcher = CodeWatcher::new(&db_path, &repo_root, "test");

        let publication = watcher
            .establish_graph_publication_with_io(&store, &crate::index::FileSystemIndexEpilogueIo)
            .unwrap();
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: "repo:watcher-failure".into(),
                url: "file:///watcher-failure".into(),
                indexed_sha: "watch".into(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: None,
            })
            .unwrap();
        let error = watcher
            .finalize_graph_publication_with_io(publication, &FailingGenerationPublicationIo)
            .unwrap_err();

        assert!(error.to_string().contains("generation-persistence"));
        assert!(marker_path.exists());
        assert!(!pagerank_path.exists());
        drop(store);

        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        assert_ne!(reopened.graph_generation(), stale_generation);
        reopened.load_pagerank_cache(&pagerank_path).unwrap();
        assert!(reopened.pagerank_scores().is_err());
    }

    #[test]
    fn skip_dir_detection() {
        let skipped = |p: &str| {
            crate::index::path_in_skip_dirs(
                Path::new(p),
                crate::index::SKIP_DIRS,
                crate::index::nothing_unskipped(),
                &|_| false,
            )
        };
        assert!(skipped("/repo/node_modules/foo/bar.js"));
        assert!(skipped("/repo/.git/HEAD"));
        assert!(!skipped("/repo/src/main.rs"));
    }

    /// nw-808: a commit that changes no source file only writes `.git`, which
    /// indexing skips, so the live loop used to leave `indexed_sha` behind
    /// HEAD. Record that HEAD when status shows no modified or untracked
    /// indexable source, the graph already holds those sources, and no
    /// resolution debt. A dirty source stays behind. A dirty non-source file
    /// does not. Filemeta stays untouched so the incremental SHA short-circuit
    /// is not paired with a fake stat refresh.
    #[test]
    fn watcher_records_head_after_a_source_free_commit_but_not_a_dirty_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.js"), "export function a() { return 1; }\n").unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "src/a.js"]);
        git(&["commit", "-m", "base"]);
        let head = || -> String {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git rev-parse HEAD failed");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let base = head();
        assert!(super::git_head_or_refs_event(
            &root,
            &[],
            &root.join(".git/HEAD")
        ));
        assert!(super::git_head_or_refs_event(
            &root,
            &[],
            &root.join(".git/refs/heads/main")
        ));
        assert!(super::git_head_or_refs_event(
            &root,
            &[],
            &root.join(".git/packed-refs")
        ));
        assert!(!super::git_head_or_refs_event(
            &root,
            &[],
            &root.join(".git/refs/remotes/origin/main")
        ));
        assert!(!super::git_head_or_refs_event(
            &root,
            &[],
            &root.join(".git/objects/pack/pack")
        ));
        assert!(!super::git_head_or_refs_event(
            &root,
            &[],
            &root.join(".git/index")
        ));
        assert!(!super::git_head_or_refs_event(
            &root,
            &[],
            &root.join("src/a.js")
        ));
        assert!(super::is_dot_git_metadata(
            &root,
            &[],
            &root.join(".git/objects/pack/pack")
        ));

        let db = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        crate::index::index_directory_with_store(
            &store, &root, &db, "test", &url, &base, true, None,
        )
        .unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let filemeta = crate::sidecar_path(&db, ".filemeta.json");
        let filemeta_bytes = br#"{"sentinel":"nw-808-filemeta"}"#;
        std::fs::write(&filemeta, filemeta_bytes).unwrap();
        let indexed = || store.lookup_repo(&uid).unwrap().unwrap().indexed_sha;

        git(&["commit", "--allow-empty", "-m", "no source change"]);
        let clean = head();
        assert_ne!(clean, base);
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(indexed(), clean, "a clean source-free commit records HEAD");

        std::fs::write(root.join("README.md"), "notes\n").unwrap();
        git(&["commit", "--allow-empty", "-m", "still no source change"]);
        let with_readme = head();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            with_readme,
            "a dirty non-source file does not keep indexed_sha behind HEAD"
        );

        watcher
            .save_resolution_debt(&uid, &[root.join("src/a.js")])
            .unwrap();
        git(&["commit", "--allow-empty", "-m", "while resolution is owed"]);
        let while_debt = head();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            with_readme,
            "resolution debt keeps the recorded SHA behind {while_debt}"
        );
        std::fs::remove_file(watcher.resolution_debt_path(&uid)).unwrap();

        std::fs::write(
            root.join("src/extra.js"),
            "export function extra() { return 2; }\n",
        )
        .unwrap();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            with_readme,
            "an untracked indexable source must not be marked fresh at {while_debt}"
        );
        std::fs::remove_file(root.join("src/extra.js")).unwrap();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            while_debt,
            "once the indexable drift is gone, the applied HEAD is recorded"
        );
        assert_eq!(
            std::fs::read(&filemeta).unwrap(),
            filemeta_bytes,
            "recording HEAD must not refresh filemeta"
        );
    }

    /// A clean `git status` is not a graph match. `src/missed.js` stays
    /// committed and is removed from the graph only; an empty commit moves
    /// HEAD. Recording that HEAD would make a later incremental index see
    /// `indexed_sha == HEAD`, add nothing, and leave `missed.js` absent.
    /// The SHA stays on the previous commit until the graph holds the file.
    /// A dirty source still does not advance.
    #[test]
    fn missed_committed_source_keeps_indexed_sha_behind_head() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let missed_body = "export function missed() { return 1; }\n";
        std::fs::write(
            root.join("src/kept.js"),
            "export function kept() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/missed.js"), missed_body).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "src/kept.js", "src/missed.js"]);
        git(&["commit", "-m", "base"]);
        let head = || -> String {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git rev-parse HEAD failed");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let base = head();
        let db = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        crate::index::index_directory_with_store(
            &store, &root, &db, "test", &url, &base, true, None,
        )
        .unwrap();
        assert!(store.get_repo_resolver_inputs(&uid).unwrap().is_some());
        let txn = store.begin_transaction().unwrap();
        GraphStore::delete_symbols_in_file_on(&txn, &uid, "src/missed.js").unwrap();
        GraphStore::delete_file_node_on(&txn, &nestweaver_schema::file_uid(&uid, "src/missed.js"))
            .unwrap();
        store.commit_transaction(&txn).unwrap();
        drop(txn);
        let watcher = CodeWatcher::new(&db, &root, "test");
        let indexed = || store.lookup_repo(&uid).unwrap().unwrap().indexed_sha;
        let graph_paths = || -> Vec<String> {
            let mut paths = store
                .list_file_hashes_by_repo(&uid)
                .unwrap()
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>();
            paths.sort();
            paths
        };
        assert_eq!(graph_paths(), vec!["src/kept.js".to_string()]);

        git(&["commit", "--allow-empty", "-m", "no source change"]);
        let clean = head();
        assert_ne!(clean, base);
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(status.status.success());
        assert!(
            status.stdout.is_empty(),
            "the missed file is committed, so status is clean: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            base,
            "a committed source missing from the graph keeps indexed_sha behind {clean}"
        );
        assert_eq!(graph_paths(), vec!["src/kept.js".to_string()]);

        std::fs::write(
            root.join("src/extra.js"),
            "export function extra() { return 2; }\n",
        )
        .unwrap();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            base,
            "a dirty source tree must not advance indexed_sha to {clean}"
        );
        std::fs::remove_file(root.join("src/extra.js")).unwrap();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            base,
            "clearing the dirty file leaves the missing graph source behind {clean}"
        );

        let txn = store.begin_transaction().unwrap();
        GraphStore::clear_repo_resolver_inputs_on(&txn, &uid).unwrap();
        GraphStore::insert_file_on(
            &txn,
            &nestweaver_schema::File {
                uid: nestweaver_schema::file_uid(&uid, "src/missed.js"),
                path: "src/missed.js".to_string(),
                repo_uid: uid.clone(),
                content_hash: crate::hash::blake3_hex(missed_body),
            },
        )
        .unwrap();
        store.commit_transaction(&txn).unwrap();
        drop(txn);
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            base,
            "matching source hashes without a resolver proof must not advance HEAD"
        );
        // Establish the proof through a real publication while deliberately
        // recording the older SHA. HEAD tracking must now advance it.
        crate::index::index_directory_with_store(
            &store, &root, &db, "test", &url, &base, true, None,
        )
        .unwrap();
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            indexed(),
            clean,
            "once every committed source is in the graph, the clean HEAD is recorded"
        );
        assert_eq!(
            graph_paths(),
            vec!["src/kept.js".to_string(), "src/missed.js".to_string()]
        );
    }

    /// A committed source that is gone from the working tree (deleted, not
    /// committed) must not fail the incremental index or leave coverage
    /// reading complete.
    #[test]
    fn incremental_index_discloses_an_unreadable_missed_source_and_still_records_head() {
        assert_missing_source_disclosure_and_recovery(false);
    }

    #[test]
    fn server_incremental_index_retries_missing_sources_at_the_same_sha() {
        assert_missing_source_disclosure_and_recovery(true);
    }

    fn assert_missing_source_disclosure_and_recovery(server_mode: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let missed_body = "export function missed() { return 1; }\n";
        std::fs::write(
            root.join("src/kept.js"),
            "export function kept() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/missed.js"), missed_body).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "src/kept.js", "src/missed.js"]);
        git(&["commit", "-m", "base"]);
        let head = || -> String {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git rev-parse HEAD failed");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let base = head();
        let db = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: uid.clone(),
                url: url.clone(),
                indexed_sha: base.clone(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: Some(root.display().to_string()),
            })
            .unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: nestweaver_schema::file_uid(&uid, "src/kept.js"),
                path: "src/kept.js".to_string(),
                repo_uid: uid.clone(),
                content_hash: crate::hash::blake3_hex(
                    &std::fs::read_to_string(root.join("src/kept.js")).unwrap(),
                ),
            })
            .unwrap();
        let reader = crate::content_reader::FilesystemReader::with_limits(
            &root,
            crate::index_limits::IndexLimits::default(),
        );
        store
            .set_repo_index_policy(&uid, &reader.eligibility_fingerprint())
            .unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        git(&["commit", "--allow-empty", "-m", "no source change"]);
        let clean = head();
        assert_ne!(clean, base);
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            base,
            "precondition: indexed_sha stays behind {clean} while missed.js is absent"
        );
        drop(store);

        // Deleted from the working tree but still committed: it cannot be
        // prepared. That must not block the index, and must not read complete.
        std::fs::remove_file(root.join("src/missed.js")).unwrap();
        let index = || {
            if server_mode {
                let store = GraphStore::open_or_create(&db).unwrap();
                let reader = crate::content_reader::FilesystemReader::new(&root);
                crate::index::incremental_index_with_reader_and_write_gate(
                    &reader,
                    &root,
                    &store,
                    "test",
                    &url,
                    &head(),
                    || Ok(()),
                )
                .unwrap()
            } else {
                crate::index::incremental_index(&root, &db, "test", &url).unwrap()
            }
        };
        let result = index();
        assert_eq!(result.files_added, 0, "{result:?}");
        assert!(
            result.skipped_files.iter().any(|skipped| {
                skipped.path == "src/missed.js"
                    && skipped.reason_code == nestweaver_parser::SkipReasonCode::ReadError
            }),
            "the unreadable committed source must be disclosed: {:?}",
            result.skipped_files
        );
        let store = GraphStore::open_or_create(&db).unwrap();
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            clean,
            "HEAD is recorded even though the committed source could not be restored"
        );
        let generation = store.graph_generation();
        drop(store);

        // Same commit, same missing source: a second invocation must not
        // clear coverage merely because the first invocation recorded HEAD.
        for _ in 0..2 {
            let repeated = index();
            assert_eq!(repeated.files_added, 0, "{repeated:?}");
            assert_eq!(repeated.files_skipped, repeated.skipped_files.len());
            assert_eq!(
                repeated
                    .skipped_files
                    .iter()
                    .filter(|skipped| {
                        skipped.path == "src/missed.js"
                            && skipped.reason_code == nestweaver_parser::SkipReasonCode::ReadError
                    })
                    .count(),
                1,
                "{repeated:?}"
            );
            let store = GraphStore::open_or_create(&db).unwrap();
            assert_eq!(
                store.graph_generation(),
                generation,
                "reporting the same read failure must not republish the graph"
            );
        }

        // A restored source can still be ineligible. Report its actual skip
        // reason instead of clearing the gap or continuing to call it unreadable.
        std::fs::write(root.join("src/missed.js"), b"binary\0source").unwrap();
        let binary = index();
        assert_eq!(binary.files_added, 0, "{binary:?}");
        assert_eq!(binary.skipped_files.len(), 1, "{binary:?}");
        assert_eq!(
            binary.skipped_files[0].reason_code,
            nestweaver_parser::SkipReasonCode::Binary
        );
        let store = GraphStore::open_or_create(&db).unwrap();
        assert_eq!(store.graph_generation(), generation);
        drop(store);

        // Restoring the bytes needs no commit: the same-SHA path must repair
        // the graph through the ordinary publication transaction.
        std::fs::write(root.join("src/missed.js"), missed_body).unwrap();
        let restored = index();
        assert_eq!(restored.files_added, 1, "{restored:?}");
        assert!(restored.skipped_files.is_empty(), "{restored:?}");
        let store = GraphStore::open_or_create(&db).unwrap();
        assert_eq!(store.lookup_repo(&uid).unwrap().unwrap().indexed_sha, clean);
        assert!(!store.lookup_symbols_by_name("missed").unwrap().is_empty());
        let restored_generation = store.graph_generation();
        drop(store);
        let steady = index();
        assert_eq!(steady.files_added, 0, "{steady:?}");
        assert!(steady.skipped_files.is_empty(), "{steady:?}");
        let store = GraphStore::open_or_create(&db).unwrap();
        assert_eq!(
            store.graph_generation(),
            restored_generation,
            "a healthy unchanged run must stay read-only"
        );
    }

    /// `record_applied_head` leaves `indexed_sha` behind when `src/missed.js`
    /// is committed and absent from the graph. The following incremental index
    /// sees an empty `indexed_sha..HEAD` diff, so it must put that file back
    /// in the same transaction that records HEAD.
    #[test]
    fn incremental_index_restores_missed_committed_source_before_recording_head() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let missed_body = "export function missed() { return 1; }\n";
        std::fs::write(
            root.join("src/kept.js"),
            "export function kept() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/missed.js"), missed_body).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "src/kept.js", "src/missed.js"]);
        git(&["commit", "-m", "base"]);
        let head = || -> String {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git rev-parse HEAD failed");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let base = head();
        let db = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: uid.clone(),
                url: url.clone(),
                indexed_sha: base.clone(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: Some(root.display().to_string()),
            })
            .unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: nestweaver_schema::file_uid(&uid, "src/kept.js"),
                path: "src/kept.js".to_string(),
                repo_uid: uid.clone(),
                content_hash: crate::hash::blake3_hex(
                    &std::fs::read_to_string(root.join("src/kept.js")).unwrap(),
                ),
            })
            .unwrap();
        let reader = crate::content_reader::FilesystemReader::with_limits(
            &root,
            crate::index_limits::IndexLimits::default(),
        );
        store
            .set_repo_index_policy(&uid, &reader.eligibility_fingerprint())
            .unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        git(&["commit", "--allow-empty", "-m", "no source change"]);
        let clean = head();
        assert_ne!(clean, base);
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            base,
            "precondition: indexed_sha stays behind {clean} while missed.js is absent"
        );
        drop(store);

        let result = crate::index::incremental_index(&root, &db, "test", &url).unwrap();
        assert!(
            !result.fell_back_to_full,
            "the empty commit range must stay on the incremental path"
        );
        assert_eq!(
            result.files_added, 1,
            "only the missing committed source is added"
        );

        let store = GraphStore::open_or_create(&db).unwrap();
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            clean,
            "HEAD is recorded once the missing file is back in the graph"
        );
        let mut paths = store
            .list_file_hashes_by_repo(&uid)
            .unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            vec!["src/kept.js".to_string(), "src/missed.js".to_string()]
        );
        let names = store
            .symbols_in_file_in_repo("src/missed.js", &uid)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.name)
            .collect::<Vec<_>>();
        assert!(
            names.iter().any(|name| name == "missed"),
            "restored file must be parsed, got {names:?}"
        );
    }

    /// A linked worktree's `.git` is a file. A source-free commit updates the
    /// git dir and common dir outside the checkout, so a watcher subscribed
    /// only to the worktree root never calls `record_applied_head`.
    #[cfg(unix)]
    #[test]
    fn linked_worktree_source_free_commit_advances_indexed_sha_while_the_watcher_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.js"), "export function a() { return 1; }\n").unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed in {}", cwd.display());
        };
        git(&root, &["init"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["add", "src/a.js"]);
        git(&root, &["commit", "-m", "base"]);
        let wt_path = std::fs::canonicalize(dir.path()).unwrap().join("wt");
        let wt_arg = wt_path.display().to_string();
        git(&root, &["worktree", "add", "-b", "wt", &wt_arg]);
        let wt = std::fs::canonicalize(&wt_path).unwrap();
        assert!(
            wt.join(".git").is_file(),
            "a linked worktree .git is a file"
        );
        let external = super::external_git_metadata_dirs(&wt);
        assert!(
            !external.is_empty(),
            "git dir and common dir sit outside {}",
            wt.display()
        );
        assert!(
            external.iter().all(|dir| !dir.starts_with(&wt)),
            "external git dirs must stay outside the checkout: {external:?}"
        );
        let common = external
            .iter()
            .find(|dir| dir.join("refs").is_dir())
            .cloned()
            .expect("common git dir has refs");
        assert!(super::git_head_or_refs_event(
            &wt,
            &external,
            &common.join("refs/heads/wt")
        ));
        assert!(super::git_head_or_refs_event(
            &wt,
            &external,
            &common.join("logs/refs/heads/wt")
        ));
        assert!(!super::git_head_or_refs_event(
            &wt,
            &external,
            &common.join("refs/remotes/origin/main")
        ));
        assert!(!super::git_head_or_refs_event(
            &wt,
            &external,
            &common.join("objects/pack/pack")
        ));
        assert!(super::is_dot_git_metadata(
            &wt,
            &external,
            &common.join("objects/pack/pack")
        ));
        assert!(!super::is_dot_git_metadata(
            &wt,
            &external,
            &wt.join("src/a.js")
        ));

        let head = |cwd: &Path| -> String {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(output.status.success(), "git rev-parse HEAD failed");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let base = head(&wt);
        let db = dir.path().join("graph.lbug");
        let url = format!("file://{}", wt.display());
        crate::index::index_directory(&wt, &db, "test", &url, &base).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let (stop, handle) =
            spawn_live_code_watcher(CodeWatcher::new(&db, &wt, "test"), store.clone(), 100);

        git(&wt, &["commit", "--allow-empty", "-m", "no source change"]);
        let clean = head(&wt);
        assert_ne!(clean, base);
        wait_until("indexed_sha to follow the linked worktree commit", || {
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha == clean
        });
        let untracked = wt.join("src/untracked.js");
        std::fs::write(&untracked, "export function untracked() {}\n").unwrap();
        wait_until("untracked symbol to be indexed", || {
            store.lookup_symbols_by_name("untracked").unwrap().len() == 1
        });
        let exclude = crate::git_cmd::registered_checkout_git_path(&wt, "info/exclude").unwrap();
        let replacement = exclude.with_file_name("exclude.tmp");
        std::fs::write(&replacement, "src/untracked.js\n").unwrap();
        std::fs::rename(&replacement, &exclude).unwrap();
        wait_until("shared exclude to remove the untracked symbol", || {
            store
                .lookup_symbols_by_name("untracked")
                .unwrap()
                .is_empty()
        });
        std::fs::remove_file(&exclude).unwrap();
        wait_until("deleted shared exclude to restore the symbol", || {
            store.lookup_symbols_by_name("untracked").unwrap().len() == 1
        });
        stop.stop();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn startup_event_drain_replays_every_queued_batch() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Ok(vec![PathBuf::from("openapi.yaml")])).unwrap();
        tx.send(Ok(vec![PathBuf::from("ItemsController.java")]))
            .unwrap();
        let (replay, errors) = drain_queued_events(&rx);
        assert!(errors.is_empty());
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0], PathBuf::from("openapi.yaml"));
        assert_eq!(replay[1], PathBuf::from("ItemsController.java"));
    }

    /// Index a small JS fixture repo (a.js ← b.js ← c.js) into an in-memory
    /// store under its `file://` identity, returning the store, repo uid,
    /// and canonical repo root.
    fn index_fixture_repo(dir: &tempfile::TempDir) -> (GraphStore, String, PathBuf) {
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(repo_root.join("src")).unwrap();
        std::fs::write(
            repo_root.join("src/a.js"),
            "export function helper() { return 7; }\n",
        )
        .unwrap();
        std::fs::write(
            repo_root.join("src/b.js"),
            "import { helper } from './a.js';\nexport function alpha() { return helper() + 1; }\n",
        )
        .unwrap();
        std::fs::write(
            repo_root.join("src/c.js"),
            "import { alpha } from './b.js';\nexport function gamma() { return alpha() * 2; }\n",
        )
        .unwrap();

        let canonical_root = std::fs::canonicalize(&repo_root).unwrap();
        let file_url = format!("file://{}", canonical_root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &file_url);
        let (_result, store) =
            crate::index::index_directory_in_memory(&repo_root, "test", &file_url, "sha1").unwrap();
        (store, r_uid, canonical_root)
    }

    fn index_contract_fixture(dir: &tempfile::TempDir) -> (GraphStore, String, String, PathBuf) {
        let repo_root = dir.path().join("contract-repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        std::fs::write(
            repo_root.join("openapi.yaml"),
            "openapi: 3.0.0\ninfo: { title: t, version: \"1\" }\npaths:\n  /v1/items:\n    get:\n      responses: { \"200\": { description: ok } }\n",
        )
        .unwrap();
        std::fs::write(
            repo_root.join("ItemsController.java"),
            "@RestController\n@RequestMapping(\"/v1/items\")\npublic class ItemsController {\n  @GetMapping\n  public void list() {}\n}\n",
        )
        .unwrap();
        let canonical_root = std::fs::canonicalize(&repo_root).unwrap();
        let repo_url = format!("file://{}", canonical_root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
        let (_result, store) =
            crate::index::index_directory_in_memory(&canonical_root, "test", &repo_url, "sha1")
                .unwrap();
        (store, r_uid, repo_url, canonical_root)
    }

    fn uid_of(store: &GraphStore, r_uid: &str, name: &str) -> String {
        store
            .lookup_symbols_by_repo(r_uid)
            .unwrap()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("symbol {name} should be indexed"))
            .uid
    }

    fn git_init(root: &Path) {
        let output = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "git init failed");
    }

    #[test]
    fn watcher_refuses_foreign_origin_during_batch_and_head_publication() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.test/original.git",
        ]);
        let file = root.join("main.js");
        std::fs::write(&file, "export function trusted() { return 1; }\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let indexed = git(&["rev-parse", "HEAD"]);
        let url = "https://example.test/original.git";
        let uid = nestweaver_schema::repo_uid("test", url);
        let db = dir.path().join("graph.lbug");
        crate::index::index_directory(&root, &db, "test", url, &indexed).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        std::fs::write(&file, "export function foreign() { return 2; }\n").unwrap();
        // The origin flips after preparation but before mutation admission.
        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                url,
                std::slice::from_ref(&file),
                &crate::index::FileSystemIndexEpilogueIo,
                || {
                    git(&[
                        "remote",
                        "set-url",
                        "origin",
                        "https://example.test/foreign.git",
                    ]);
                },
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        assert!(repo_symbol_names(&store, &uid).contains("trusted"));
        assert!(!repo_symbol_names(&store, &uid).contains("foreign"));
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            indexed
        );
        let generation = store.graph_generation();
        let manifest = root.join("package.json");
        std::fs::write(&manifest, "{\"name\":\"foreign\"}\n").unwrap();
        let manifest_outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                url,
                std::slice::from_ref(&manifest),
                &crate::index::FileSystemIndexEpilogueIo,
                || {},
            )
            .unwrap();
        assert!(matches!(
            manifest_outcome,
            WatchBatchOutcome::Skipped { .. }
        ));
        assert_eq!(store.graph_generation(), generation);
        std::fs::remove_file(manifest).unwrap();
        // An empty commit exercises the separate HEAD-only path.
        std::fs::write(&file, "export function trusted() { return 1; }\n").unwrap();
        git(&["commit", "-q", "--allow-empty", "-m", "empty"]);
        assert!(watcher.record_applied_head(&store, &uid, false).is_err());
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            indexed
        );
        git(&["remote", "set-url", "origin", url]);
        watcher.record_applied_head(&store, &uid, false).unwrap();
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            git(&["rev-parse", "HEAD"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn watcher_accepts_verified_git_directory_index() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let root = parent.join("component");
        std::fs::create_dir_all(&root).unwrap();
        let parent = std::fs::canonicalize(parent).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        git_init(&parent);
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(&parent)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let file = root.join("main.js");
        std::fs::write(&file, "export function before() { return 1; }\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let (_result, store) =
            crate::index::index_directory_in_memory(&root, "test", &url, &head).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::write(&file, "export function after() { return 2; }\n").unwrap();
        assert!(matches!(
            watcher
                .process_batch_with_io_and_hook(
                    &store,
                    &uid,
                    &url,
                    &[file],
                    &crate::index::FileSystemIndexEpilogueIo,
                    || {}
                )
                .unwrap(),
            WatchBatchOutcome::Published { .. }
        ));
        assert!(repo_symbol_names(&store, &uid).contains("after"));
    }

    #[test]
    fn watch_first_unborn_git_root_accepts_later_edits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        git_init(&root);
        let file = root.join("main.js");
        std::fs::write(&file, "export function before() { return 1; }\n").unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let store = GraphStore::in_memory().unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        assert!(matches!(
            watcher
                .process_batch_with_io_and_hook(
                    &store,
                    &uid,
                    &url,
                    std::slice::from_ref(&file),
                    &crate::index::FileSystemIndexEpilogueIo,
                    || {}
                )
                .unwrap(),
            WatchBatchOutcome::Published { .. }
        ));
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            "watch"
        );
        std::fs::write(&file, "export function after() { return 2; }\n").unwrap();
        assert!(matches!(
            watcher
                .process_batch_with_io_and_hook(
                    &store,
                    &uid,
                    &url,
                    &[file],
                    &crate::index::FileSystemIndexEpilogueIo,
                    || {}
                )
                .unwrap(),
            WatchBatchOutcome::Published { .. }
        ));
        assert!(repo_symbol_names(&store, &uid).contains("after"));
    }

    #[test]
    fn watcher_new_registration_collision_is_scoped_to_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _, root) = index_fixture_repo(&dir);
        let url = format!("file://{}", root.display());
        let other_uid = nestweaver_schema::repo_uid("other", &url);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "other");
        assert!(
            watcher
                .verified_registration(&store, &other_uid)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn watcher_accepts_legacy_no_origin_path_alias_but_rejects_changed_origin() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, root) = index_fixture_repo(&dir);
        let alias = dir.path().join("repo-alias");
        symlink(&root, &alias).unwrap();
        store
            .update_repo_root_path(&uid, alias.to_str().unwrap())
            .unwrap();
        git_init(&root);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        assert!(matches!(
            watcher.verified_registration(&store, &uid).unwrap(),
            Some(crate::repo_head::RegisteredRoot::Local { head: None })
        ));
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["commit", "--allow-empty", "-qm", "initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        store.update_repo_sha(&uid, &head).unwrap();
        let repo = store.lookup_repo(&uid).unwrap().unwrap();
        assert!(
            matches!(crate::repo_head::registered_root_in_store(&store, &repo), crate::repo_head::RegisteredRoot::Local { head: Some(found) } if found == head)
        );
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.test/foreign.git",
        ]);
        assert!(watcher.verified_registration(&store, &uid).is_err());
        git(&["remote", "remove", "origin"]);
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        git_init(&other);
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-qm",
                "other",
            ])
            .current_dir(&other)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success());
        store
            .update_repo_root_path(&uid, other.to_str().unwrap())
            .unwrap();
        let repo = store.lookup_repo(&uid).unwrap().unwrap();
        assert_eq!(
            crate::repo_head::registered_root_in_store(&store, &repo),
            crate::repo_head::RegisteredRoot::Unverifiable
        );
    }

    #[test]
    fn watch_first_refuses_identity_change_before_initial_publication() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        git_init(&root);
        let file = root.join("main.js");
        std::fs::write(&file, "export function initial() { return 1; }\n").unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let store = GraphStore::in_memory().unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        let mut origin_changed = false;
        let result = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                &url,
                &[file],
                &crate::index::FileSystemIndexEpilogueIo,
                || {
                    let output = std::process::Command::new("git")
                        .args([
                            "remote",
                            "add",
                            "origin",
                            "https://example.test/foreign.git",
                        ])
                        .current_dir(&root)
                        .output()
                        .unwrap();
                    assert!(output.status.success());
                    origin_changed = true;
                },
            )
            .unwrap();
        assert!(matches!(result, WatchBatchOutcome::Skipped { .. }));
        assert!(
            origin_changed,
            "fixture must change identity after preparation"
        );
        assert!(store.lookup_repo(&uid).unwrap().is_none());
    }

    fn graphed_paths(store: &GraphStore, r_uid: &str) -> Vec<String> {
        let mut files: Vec<String> = store
            .list_files_by_repo(r_uid)
            .unwrap()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        files.sort();
        files
    }

    /// QA: 20,000 touched files under a gitignored directory held the write
    /// lock for 451 s in one batch (5,000 took 25 s: quadratic), and
    /// `rm -rf` of it for 20+ minutes. Expansion must do work linear in the
    /// batch: no walk for file events, one containment probe per graphed file
    /// (not per graphed file per event), and nothing to publish for ignored,
    /// skipped or vanished paths the graph never held.
    #[test]
    fn churn_in_ignored_skipped_and_vanished_paths_expands_in_linear_work() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        git_init(&root);
        std::fs::write(root.join(".gitignore"), "bigign/\n").unwrap();
        let graphed = graphed_paths(&store, &r_uid);
        assert_eq!(graphed.len(), 3, "{graphed:?}");
        const N: usize = 3000;
        let mut events = Vec::new();
        for (dir_name, exists) in [
            ("bigign", true),
            ("node_modules/pkg", true),
            ("gone", false),
        ] {
            let parent = root.join(dir_name);
            if exists {
                std::fs::create_dir_all(&parent).unwrap();
            }
            for index in 0..N {
                let path = parent.join(format!("f{index}.ts"));
                if exists {
                    std::fs::write(&path, format!("export function f{index}() {{}}\n")).unwrap();
                }
                events.push(path);
            }
        }
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        let reader = crate::content_reader::FilesystemReader::new(&root);
        let url = format!("file://{}", root.display());
        let _ = expansion_witness::take();
        let started = Instant::now();
        let relevant = watcher
            .expand_event_paths(&store, &r_uid, &reader, &url, &events)
            .unwrap();
        let elapsed = started.elapsed();
        let (walks, probes) = expansion_witness::take();
        assert!(
            relevant.is_empty(),
            "{:?}",
            &relevant[..relevant.len().min(5)]
        );
        assert_eq!(walks, 0, "file events need no subtree walk");
        assert_eq!(
            probes,
            graphed.len(),
            "one containment probe per graphed file, independent of the {} events",
            events.len()
        );
        // Generous: the quadratic version needed ~25 s for 5,000 events.
        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");

        let outcome = process_fixture_batch(&watcher, &store, &r_uid, &root, &events);
        assert!(
            matches!(outcome, WatchBatchOutcome::Unchanged),
            "{outcome:?}"
        );
        assert_eq!(graphed_paths(&store, &r_uid), graphed);

        // Counterweight: a visible new file beside the churn still publishes.
        let kept = root.join("src/kept.js");
        std::fs::write(&kept, "export function kept() { return 1; }\n").unwrap();
        events.push(kept);
        let relevant = watcher
            .expand_event_paths(&store, &r_uid, &reader, &url, &events)
            .unwrap();
        assert_eq!(relevant, vec![root.join("src/kept.js")]);
    }

    /// A stop request (the daemon's drain sets it) abandons a batch that has
    /// not published, so a long batch cannot hold the write lease past the
    /// drain ceiling; the graph is unchanged and nothing reads as published.
    #[test]
    fn a_stop_request_abandons_an_unpublished_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let before = graphed_paths(&store, &r_uid);
        let added = root.join("src/added.js");
        std::fs::write(&added, "export function added() { return 1; }\n").unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        watcher.shutdown_handle().stop();
        let outcome = process_fixture_batch(&watcher, &store, &r_uid, &root, &[added]);
        let WatchBatchOutcome::Skipped { reason } = outcome else {
            panic!("a stopping watcher must not publish: {outcome:?}");
        };
        assert!(
            reason.downcast_ref::<WatchBatchStopped>().is_some(),
            "{reason:#}"
        );
        assert_eq!(graphed_paths(&store, &r_uid), before);
    }

    /// QA: files newly ignored by a `.gitignore` edit stayed in the graph
    /// (even across a watcher restart) and newly un-ignored files were not
    /// added until restart. An ignore-file edit re-evaluates its directory;
    /// the startup reconciliation retracts graphed sources the walk hides.
    #[test]
    fn ignore_rule_edits_retract_and_admit_sources() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        git_init(&root);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        let gitignore = root.join(".gitignore");
        std::fs::write(
            root.join("src/d.js"),
            "export function delta() { return 4; }\n",
        )
        .unwrap();

        std::fs::write(&gitignore, "src/c.js\nsrc/d.js\n").unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            std::slice::from_ref(&gitignore),
        );
        assert_eq!(graphed_paths(&store, &r_uid), vec!["src/a.js", "src/b.js"]);

        std::fs::write(&gitignore, "src/c.js\n").unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            std::slice::from_ref(&gitignore),
        );
        assert_eq!(
            graphed_paths(&store, &r_uid),
            vec!["src/a.js", "src/b.js", "src/d.js"],
            "an un-ignored source is added without a restart"
        );

        // While nothing watched: c.js is re-admitted, then b.js is ignored.
        std::fs::write(&gitignore, "").unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            std::slice::from_ref(&gitignore),
        );
        assert!(graphed_paths(&store, &r_uid).contains(&"src/c.js".to_string()));
        std::fs::write(&gitignore, "src/b.js\n").unwrap();
        let drift = watcher
            .startup_drift(&store, &r_uid, &format!("file://{}", root.display()))
            .unwrap();
        assert_eq!(drift.replay, vec![root.join("src/b.js")], "{drift:?}");
        process_fixture_batch(&watcher, &store, &r_uid, &root, &drift.replay);
        assert_eq!(
            graphed_paths(&store, &r_uid),
            vec!["src/a.js", "src/c.js", "src/d.js"]
        );
        assert_eq!(
            super::ignore_rules_scope(Path::new("src/.gitignore")),
            Some(Path::new("src"))
        );
        assert_eq!(
            super::ignore_rules_scope(Path::new(".git/info/exclude")),
            Some(Path::new(""))
        );
        assert_eq!(super::ignore_rules_scope(Path::new("src/a.js")), None);
    }

    /// The walk discloses a tracked gitignored source and indexing keeps it out
    /// of the graph. A save event must not publish it, or every later index
    /// would fall back to a full reindex to retract it again.
    #[test]
    fn watcher_keeps_tracked_gitignored_sources_out_of_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        std::fs::write(root.join(".gitignore"), "src/ignored.js\n").unwrap();
        // The walk also honours `.ignore`, which `git check-ignore` does not.
        std::fs::write(root.join(".ignore"), "src/dot_ignored.js\n").unwrap();
        let ignored = root.join("src/ignored.js");
        let dot_ignored = root.join("src/dot_ignored.js");
        let kept = root.join("src/kept_new.js");
        std::fs::write(&ignored, "export function ignoredFn() { return 1; }\n").unwrap();
        std::fs::write(
            &dot_ignored,
            "export function dotIgnoredFn() { return 3; }\n",
        )
        .unwrap();
        std::fs::write(&kept, "export function keptFn() { return 2; }\n").unwrap();
        git(&["add", "-f", "."]);
        let reader = crate::content_reader::FilesystemReader::new(&root);
        crate::content_reader::ContentReader::list_files(&reader).unwrap();
        assert!(
            crate::content_reader::ContentReader::skipped_dirs(&reader)
                .iter()
                .filter(|row| row.reason == crate::content_reader::TRACKED_BUT_IGNORED_REASON)
                .count()
                == 2,
            "precondition: the walk discloses both tracked ignored sources"
        );
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[ignored, dot_ignored, kept.clone()],
        );
        let files: Vec<String> = store
            .list_files_by_repo(&r_uid)
            .unwrap()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        assert!(
            !files.iter().any(|path| path == "src/ignored.js"),
            "{files:?}"
        );
        assert!(
            !files.iter().any(|path| path == "src/dot_ignored.js"),
            "{files:?}"
        );
        assert!(
            files.iter().any(|path| path == "src/kept_new.js"),
            "{files:?}"
        );
        let graphed = |store: &GraphStore| -> Vec<String> {
            store
                .list_files_by_repo(&r_uid)
                .unwrap()
                .into_iter()
                .map(|(_, path)| path)
                .collect()
        };

        // A source the graph holds is retracted once it becomes ignored.
        std::fs::write(root.join(".gitignore"), "src/ignored.js\nsrc/kept_new.js\n").unwrap();
        process_fixture_batch(&watcher, &store, &r_uid, &root, std::slice::from_ref(&kept));
        assert!(
            !graphed(&store).iter().any(|path| path == "src/kept_new.js"),
            "a newly ignored incumbent must be retracted"
        );

        // A directory the walk cannot list must not void the verdict for the
        // rest of the batch, nor drop coverage beneath it.
        use std::os::unix::fs::PermissionsExt;
        let locked_dir = root.join("src/locked");
        std::fs::create_dir(&locked_dir).unwrap();
        let locked = locked_dir.join("inside.js");
        std::fs::write(&locked, "export function insideFn() { return 4; }\n").unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            std::slice::from_ref(&locked),
        );
        assert!(
            graphed(&store)
                .iter()
                .any(|path| path == "src/locked/inside.js")
        );
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o111)).unwrap();
        if std::fs::read_dir(&locked_dir).is_err() {
            let ignored = root.join("src/ignored.js");
            std::fs::write(&ignored, "export function ignoredFn() { return 5; }\n").unwrap();
            std::fs::write(&locked, "export function insideFn() { return 6; }\n").unwrap();
            process_fixture_batch(&watcher, &store, &r_uid, &root, &[ignored, locked]);
            let files = graphed(&store);
            assert!(
                !files.iter().any(|path| path == "src/ignored.js"),
                "an unlistable sibling must not publish ignored sources: {files:?}"
            );
            assert!(
                files.iter().any(|path| path == "src/locked/inside.js"),
                "coverage below an unlistable directory is kept: {files:?}"
            );
        }
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn process_fixture_batch(
        watcher: &CodeWatcher,
        store: &GraphStore,
        r_uid: &str,
        root: &Path,
        paths: &[PathBuf],
    ) -> WatchBatchOutcome {
        watcher
            .process_batch_with_io(
                store,
                r_uid,
                &format!("file://{}", root.display()),
                paths,
                &crate::index::FileSystemIndexEpilogueIo,
            )
            .unwrap()
    }

    #[test]
    fn resolver_config_only_events_match_full_graph_through_missing_and_ancestor_changes() {
        for filename in ["custom.settings", "custom.ts", "custom.js"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("repo");
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::create_dir_all(root.join("a")).unwrap();
            std::fs::create_dir_all(root.join("b")).unwrap();
            std::fs::create_dir_all(root.join("config")).unwrap();
            let root = std::fs::canonicalize(root).unwrap();
            std::fs::write(root.join("src/main.ts"), "import { selected } from '@choice/target';\nexport function caller() { return selected(); }\n").unwrap();
            for name in ["a", "b"] {
                std::fs::write(
                    root.join(format!("{name}/target.ts")),
                    "export function selected() {}\n",
                )
                .unwrap();
            }
            let root_config = root.join("tsconfig.json");
            let custom = root.join(format!("config/{filename}"));
            let config = |name: &str| {
                format!(r#"{{"compilerOptions":{{"paths":{{"@choice/*":["{name}/*"]}}}}}}"#)
            };
            std::fs::write(
                &root_config,
                format!(r#"{{"extends":"./config/{filename}"}}"#),
            )
            .unwrap();
            std::fs::write(&custom, config("a")).unwrap();
            let url = format!("file://{}", root.display());
            let uid = nestweaver_schema::repo_uid("test", &url);
            let (_, store) =
                crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
            let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
            let caller = nestweaver_schema::symbol_uid(&uid, "src/main.ts", "caller", 2);
            let assert_oracle = |phase: &str, selected: Option<&str>| {
                let actual: Vec<_> = store
                    .callees_of(&caller)
                    .unwrap()
                    .into_iter()
                    .map(|s| s.file_path)
                    .collect();
                let expected: Vec<_> = selected
                    .into_iter()
                    .map(|name| format!("{name}/target.ts"))
                    .collect();
                assert_eq!(
                    actual, expected,
                    "{phase}: unchanged caller must select exact config owner"
                );
                let (_, full) =
                    crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
                let edges = |graph: &GraphStore| {
                    let mut rows: Vec<_> = graph
                        .load_typed_edges()
                        .unwrap()
                        .into_iter()
                        .map(|row| format!("{row:?}"))
                        .collect();
                    rows.sort();
                    rows
                };
                assert_eq!(
                    edges(&store),
                    edges(&full),
                    "{phase}: exact edge/property/multiplicity parity"
                );
            };
            let apply = |phase: &str, path: &Path, selected| {
                assert!(
                    matches!(
                        process_fixture_batch(&watcher, &store, &uid, &root, &[path.to_path_buf()]),
                        WatchBatchOutcome::Published { .. }
                    ),
                    "{phase}: config-only event must publish"
                );
                assert_oracle(phase, selected);
            };
            assert_oracle("initial", Some("a"));
            std::fs::write(&custom, config("b")).unwrap();
            apply("custom extends remapped", &custom, Some("b"));
            std::fs::remove_file(&custom).unwrap();
            apply("custom extends deleted", &custom, None);
            std::fs::write(&custom, config("a")).unwrap();
            apply("custom extends recreated", &custom, Some("a"));
            std::fs::remove_dir_all(root.join("config")).unwrap();
            apply("config ancestor deleted", &root.join("config"), None);
            std::fs::create_dir_all(root.join("config")).unwrap();
            std::fs::write(&custom, config("b")).unwrap();
            apply("config ancestor recreated", &root.join("config"), Some("b"));
            std::fs::remove_file(&root_config).unwrap();
            apply("root config deleted", &root_config, None);
            std::fs::write(&root_config, r#"{"extends":"./config/later.settings"}"#).unwrap();
            apply("root config selects absent probe", &root_config, None);
            let later = root.join("config/later.settings");
            std::fs::write(&later, config("a")).unwrap();
            apply("absent extends probe created", &later, Some("a"));
            std::fs::write(&root_config, config("b")).unwrap();
            apply("root aliases remapped", &root_config, Some("b"));
            let unrelated = root.join("unrelated.json");
            std::fs::write(&unrelated, config("a")).unwrap();
            let generation = store.graph_generation();
            assert!(matches!(
                process_fixture_batch(&watcher, &store, &uid, &root, &[unrelated]),
                WatchBatchOutcome::Unchanged
            ));
            assert_eq!(
                store.graph_generation(),
                generation,
                "unprobed JSON must not publish"
            );
            assert_oracle("unprobed JSON ignored", Some("b"));
            let source = root.join("src/main.ts");
            std::fs::write(&source, "import { selected } from '@choice/target';\nexport function caller() { return selected(); }\n// source-only event\n").unwrap();
            let probe_passes = RESOLVER_PROBE_PASSES.with(std::cell::Cell::get);
            apply("ordinary source-only edit", &source, Some("b"));
            assert_eq!(
                RESOLVER_PROBE_PASSES.with(std::cell::Cell::get) - probe_passes,
                2,
                "one initial discovery plus final validation; expansion must reuse supplied probes"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolver_config_symlink_targets_and_retargets_match_full_graph() {
        use std::os::unix::fs::symlink;
        for directory_link in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("repo");
            for name in ["src", "a", "b", "first", "second"] {
                std::fs::create_dir_all(root.join(name)).unwrap();
            }
            let root = std::fs::canonicalize(root).unwrap();
            std::fs::write(root.join("src/main.ts"), "import { selected } from '@choice/target';\nexport function caller() { return selected(); }\n").unwrap();
            for name in ["a", "b"] {
                std::fs::write(
                    root.join(format!("{name}/target.ts")),
                    "export function selected() {}\n",
                )
                .unwrap();
            }
            let config = |name: &str| {
                format!(r#"{{"compilerOptions":{{"paths":{{"@choice/*":["{name}/*"]}}}}}}"#)
            };
            let first = root.join("first/custom.settings");
            let second = root.join("second/custom.settings");
            std::fs::write(&first, config("a")).unwrap();
            std::fs::write(&second, config("a")).unwrap();
            let link = root.join("logical");
            let intermediate = root.join("intermediate.settings");
            let logical_config = if directory_link {
                symlink(root.join("first"), &intermediate).unwrap();
                symlink("intermediate.settings", &link).unwrap();
                link.join("custom.settings")
            } else {
                // Resolve the symlink before its following parent component:
                // bridge/../custom.settings means first/custom.settings.
                std::fs::create_dir_all(root.join("first/nested")).unwrap();
                symlink(root.join("first/nested"), root.join("bridge")).unwrap();
                symlink("bridge/../custom.settings", &intermediate).unwrap();
                symlink("intermediate.settings", &link).unwrap();
                link.clone()
            };
            let relative_config = logical_config
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap();
            std::fs::write(
                root.join("tsconfig.json"),
                format!(r#"{{"extends":"./{relative_config}"}}"#),
            )
            .unwrap();
            let url = format!("file://{}", root.display());
            let uid = nestweaver_schema::repo_uid("test", &url);
            // Start with a dangling file or directory-prefix alias.
            std::fs::remove_file(&first).unwrap();
            if directory_link {
                std::fs::remove_dir(root.join("first")).unwrap();
            }
            let (_, store) =
                crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
            let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
            let caller = nestweaver_schema::symbol_uid(&uid, "src/main.ts", "caller", 2);
            let assert_oracle = |phase: &str, selected: Option<&str>| {
                let actual: Vec<_> = store
                    .callees_of(&caller)
                    .unwrap()
                    .into_iter()
                    .map(|s| s.file_path)
                    .collect();
                assert_eq!(
                    actual,
                    selected
                        .into_iter()
                        .map(|name| format!("{name}/target.ts"))
                        .collect::<Vec<_>>(),
                    "{phase}, directory_link={directory_link}"
                );
                let (_, full) =
                    crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
                let edges = |graph: &GraphStore| {
                    let mut rows: Vec<_> = graph
                        .load_typed_edges()
                        .unwrap()
                        .into_iter()
                        .map(|row| format!("{row:?}"))
                        .collect();
                    rows.sort();
                    rows
                };
                assert_eq!(
                    edges(&store),
                    edges(&full),
                    "{phase}: exact typed property/multiplicity parity, directory_link={directory_link}"
                );
            };
            let apply = |phase: &str, event: &Path, selected: Option<&str>| {
                assert!(
                    matches!(
                        process_fixture_batch(
                            &watcher,
                            &store,
                            &uid,
                            &root,
                            &[event.to_path_buf()]
                        ),
                        WatchBatchOutcome::Published { .. }
                    ),
                    "{phase}: physical or logical config event must publish"
                );
                assert_oracle(phase, selected);
            };
            let reader = crate::content_reader::FilesystemReader::new(&root);
            let probes = watcher
                .resolver_probe_paths(&reader, &reader.list_files().unwrap())
                .unwrap()
                .0;
            assert!(probes.contains(&logical_config));
            assert!(probes.contains(&first));
            assert_eq!(
                resolver_config_event_path(&root, &logical_config)
                    .unwrap()
                    .0,
                first
            );
            assert_oracle("initial dangling alias", None);
            std::fs::create_dir_all(first.parent().unwrap()).unwrap();
            std::fs::write(&first, config("a")).unwrap();
            apply("absent physical target created", &first, Some("a"));
            // This write follows the logical symlink, but notify names its
            // physical target (including a symlinked parent directory).
            std::fs::write(&logical_config, config("b")).unwrap();
            apply("physical target edited", &first, Some("b"));
            std::fs::remove_file(&first).unwrap();
            apply("physical target deleted", &first, None);
            std::fs::write(&first, config("b")).unwrap();
            apply("physical target recreated", &first, Some("b"));
            if directory_link {
                std::fs::remove_dir_all(root.join("first")).unwrap();
                apply("physical ancestor deleted", &root.join("first"), None);
                std::fs::create_dir_all(root.join("first")).unwrap();
                std::fs::write(&first, config("b")).unwrap();
                apply(
                    "physical ancestor recreated",
                    &root.join("first"),
                    Some("b"),
                );
            }
            std::fs::remove_file(&intermediate).unwrap();
            symlink(
                if directory_link {
                    root.join("second")
                } else {
                    second.clone()
                },
                &intermediate,
            )
            .unwrap();
            apply("intermediate symlink retargeted", &intermediate, Some("a"));
            let probes = watcher
                .resolver_probe_paths(&reader, &reader.list_files().unwrap())
                .unwrap()
                .0;
            assert!(probes.contains(&logical_config));
            assert!(probes.contains(&second));
            assert!(
                !probes.contains(&first),
                "old physical config is no longer consumed"
            );
            std::fs::write(&first, config("a")).unwrap();
            let generation = store.graph_generation();
            assert!(matches!(
                process_fixture_batch(&watcher, &store, &uid, &root, &[first]),
                WatchBatchOutcome::Unchanged
            ));
            assert_eq!(
                store.graph_generation(),
                generation,
                "unused old target must not publish"
            );
            assert_oracle("unused old target ignored", Some("a"));
            std::fs::write(&logical_config, config("b")).unwrap();
            apply("new physical target edited", &second, Some("b"));
            std::fs::remove_file(&link).unwrap();
            symlink(
                if directory_link {
                    root.join("first")
                } else {
                    root.join("first/custom.settings")
                },
                &link,
            )
            .unwrap();
            apply("logical symlink retargeted", &link, Some("a"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolver_config_missing_ancestor_parent_component_stays_absent() {
        use std::os::unix::fs::symlink;
        for gate in ["missing", "missing.ts"] {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            std::fs::create_dir_all(root.join("a")).unwrap();
            std::fs::write(root.join("a/target.ts"), "export function selected() {}\n").unwrap();
            std::fs::write(root.join("main.ts"), "import { selected } from '@choice/target';\nexport function caller() { selected(); }\n").unwrap();
            std::fs::write(
                root.join("actual.settings"),
                r#"{"compilerOptions":{"paths":{"@choice/*":["a/*"]}}}"#,
            )
            .unwrap();
            let logical = root.join("custom.settings");
            symlink(format!("{gate}/../actual.settings"), &logical).unwrap();
            std::fs::write(
                root.join("tsconfig.json"),
                r#"{"extends":"./custom.settings"}"#,
            )
            .unwrap();
            let watcher = CodeWatcher::new(root.join("watch.lbug"), &root, "test");
            let reader = crate::content_reader::FilesystemReader::new(&root);
            let physical = resolver_config_event_path(&root, &logical).unwrap().0;
            assert_eq!(physical, root.join(format!("{gate}/../actual.settings")));
            assert!(
                physical.starts_with(root.join(gate)),
                "creation of first missing ancestor must deliver a config event"
            );
            let snapshot = watcher.batch_input_snapshot(&reader, &[]).unwrap();
            assert_eq!(snapshot.signatures[&logical], "absent");
            assert_eq!(snapshot.signatures[&physical], "absent");
            let prepared = PreparationReader {
                inner: &reader,
                signatures: &snapshot,
                invalidated: AtomicBool::new(false),
            };
            assert!(
                prepared
                    .read_optional_file(Path::new("custom.settings"))
                    .unwrap()
                    .is_none()
            );
            prepared.ensure_valid().unwrap();
            let url = format!("file://{}", root.display());
            let uid = nestweaver_schema::repo_uid("test", &url);
            let (_, store) =
                crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
            let caller = nestweaver_schema::symbol_uid(&uid, "main.ts", "caller", 2);
            let assert_oracle = |phase: &str, selected: bool| {
                let actual: Vec<_> = store
                    .callees_of(&caller)
                    .unwrap()
                    .into_iter()
                    .map(|s| s.file_path)
                    .collect();
                assert_eq!(
                    actual,
                    if selected {
                        vec!["a/target.ts".to_owned()]
                    } else {
                        vec![]
                    },
                    "{phase}: kernel path traversal controls optional config availability"
                );
                let (_, full) =
                    crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
                let edges = |graph: &GraphStore| {
                    let mut rows: Vec<_> = graph
                        .load_typed_edges()
                        .unwrap()
                        .into_iter()
                        .map(|row| format!("{row:?}"))
                        .collect();
                    rows.sort();
                    rows
                };
                assert_eq!(
                    edges(&store),
                    edges(&full),
                    "{phase}: exact typed graph/property/multiplicity parity"
                );
            };
            assert_oracle("missing traversal directory", false);
            let missing = root.join(gate);
            std::fs::create_dir(&missing).unwrap();
            let (snapshot, events) = watcher
                .batch_input_snapshot_with_probes(&reader, &[])
                .unwrap();
            assert!(
                events.contains(&missing),
                "retain existing traversal directory for future removal events"
            );
            assert!(
                !snapshot.signatures.contains_key(&missing),
                "event-only directories, including .ts names, are never file signatures/parser inputs"
            );
            assert!(matches!(
                process_fixture_batch(
                    &watcher,
                    &store,
                    &uid,
                    &root,
                    std::slice::from_ref(&missing)
                ),
                WatchBatchOutcome::Published { .. }
            ));
            assert_oracle("traversal directory created", true);
            std::fs::remove_dir(&missing).unwrap();
            assert!(matches!(
                process_fixture_batch(&watcher, &store, &uid, &root, &[missing]),
                WatchBatchOutcome::Published { .. }
            ));
            assert_oracle("traversal directory removed", false);
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolver_config_symlink_outside_root_never_admits_external_probe() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let external = dir.path().join("external.settings");
        std::fs::write(
            &external,
            r#"{"compilerOptions":{"paths":{"@choice/*":["secret/*"]}}}"#,
        )
        .unwrap();
        let logical = root.join("custom.settings");
        symlink(&external, &logical).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"extends":"./custom.settings"}"#,
        )
        .unwrap();
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let reader = crate::content_reader::FilesystemReader::new(&root);
        let probes = watcher
            .resolver_probe_paths(&reader, &reader.list_files().unwrap())
            .unwrap()
            .0;
        assert!(
            probes.contains(&logical),
            "retain logical input so the containment failure poisons preparation"
        );
        assert!(!probes.contains(&external));
        assert!(probes.iter().all(|path| path.starts_with(&root)));
        assert!(reader.contained_path(Path::new("custom.settings")).is_err());
        assert!(
            watcher.batch_input_snapshot(&reader, &[]).is_err(),
            "external config must not become authoritative or a deletion"
        );
        // The original reader permits missing paths; event identity must still
        // refuse a dangling target outside the root, never subscribe to it.
        std::fs::remove_file(&external).unwrap();
        let probes = watcher
            .resolver_probe_paths(&reader, &reader.list_files().unwrap())
            .unwrap()
            .0;
        assert!(!probes.contains(&external));
        assert!(probes.iter().all(|path| path.starts_with(&root)));
        assert!(watcher.batch_input_snapshot(&reader, &[]).is_err());
        std::fs::remove_file(&logical).unwrap();
        symlink("custom.settings", &logical).unwrap();
        assert!(
            reader.contained_path(Path::new("custom.settings")).is_err(),
            "preserve original cycle refusal"
        );
        assert!(
            resolver_config_event_path(&root, &logical).is_err(),
            "event-only helper is independently hop-bounded"
        );
        let snapshot = watcher.batch_input_snapshot(&reader, &[]).unwrap();
        assert!(
            snapshot.signatures[&logical].starts_with("inaccessible:"),
            "preserve the existing reader error observation, never absent or readable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_notify_delivers_custom_resolver_config_without_a_source_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.ts"), "import { selected } from '@choice/target';\nexport function caller() { selected(); }\n").unwrap();
        for name in ["a", "b"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(format!("{name}/target.ts")),
                "export function selected() {}\n",
            )
            .unwrap();
        }
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"extends":"./custom.settings"}"#,
        )
        .unwrap();
        let custom = root.join("custom.settings");
        std::fs::write(
            &custom,
            r#"{"compilerOptions":{"paths":{"@choice/*":["a/*"]}}}"#,
        )
        .unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let db = dir.path().join("graph.lbug");
        crate::index::index_directory(&root, &db, "test", &url, "sha").unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let watcher = CodeWatcher::new(&db, &root, "test");
        let (stop, handle) = spawn_live_code_watcher(watcher, Arc::clone(&store), 100);
        struct JoinWatcher(
            ShutdownHandle,
            Option<std::thread::JoinHandle<Result<(), anyhow::Error>>>,
        );
        impl Drop for JoinWatcher {
            fn drop(&mut self) {
                self.0.stop();
                if let Some(handle) = self.1.take() {
                    let result = handle.join();
                    if !std::thread::panicking() {
                        result.unwrap().unwrap();
                    }
                }
            }
        }
        let _watcher = JoinWatcher(stop, Some(handle));
        let caller = nestweaver_schema::symbol_uid(&uid, "main.ts", "caller", 2);
        assert_eq!(
            store.callees_of(&caller).unwrap()[0].file_path,
            "a/target.ts"
        );
        std::fs::write(
            &custom,
            r#"{"compilerOptions":{"paths":{"@choice/*":["b/*"]}}}"#,
        )
        .unwrap();
        wait_until("config-only live event changes exact caller target", || {
            let callees = store.callees_of(&caller).unwrap();
            callees.len() == 1 && callees[0].file_path == "b/target.ts"
        });
        // No supported source bytes changed; actual notify/debounce/admission
        // delivered the custom config through the existing publication route.
        let source = std::fs::read_to_string(root.join("main.ts")).unwrap();
        assert!(!source.contains("b/target"));
    }

    #[test]
    fn release_code_watcher_manifest_edit_and_delete_leave_durable_pending_debt() {
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, root) = index_fixture_repo(&dir);
        let db = dir.path().join("graph.lbug");
        let watcher = CodeWatcher::new(&db, &root, "test");
        let path = root.join("package.json");
        std::fs::write(&path, r#"{"name":"app","dependencies":{"dep":"1"}}"#).unwrap();
        let before = store.graph_generation();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &uid, &root, std::slice::from_ref(&path)),
            WatchBatchOutcome::ManifestPending
        ));
        assert!(store.graph_generation() > before);
        let first_debt = crate::manifest::manifest_debt_revision(&db).unwrap();
        assert!(first_debt.is_some());
        assert!(!crate::manifest::manifest_cache_path(&db).exists());
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &uid, &root, &[path]),
            WatchBatchOutcome::ManifestPending
        ));
        assert_ne!(
            crate::manifest::manifest_debt_revision(&db).unwrap(),
            first_debt
        );
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            "sha1"
        );
    }

    /// nw-601, the watcher route. A source saved into an unparsable state
    /// (syntax errors, no symbols) was republished as an empty File node,
    /// while the full and incremental index routes disclose it as a
    /// `ParseError` skip. All three must agree: the watcher drops the file's
    /// stale coverage through its existing policy-skip arm. Counterweight: a
    /// recoverable partial-error save that still yields a symbol is published.
    #[test]
    fn watcher_drops_a_source_saved_into_an_unparsable_state() {
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, root) = index_fixture_repo(&dir);
        let db = dir.path().join("graph.lbug");
        let watcher = CodeWatcher::new(&db, &root, "test");
        let file_paths = |store: &GraphStore| -> Vec<String> {
            store
                .list_files_by_repo(&uid)
                .unwrap()
                .into_iter()
                .map(|(_, path)| path)
                .collect()
        };
        assert!(file_paths(&store).contains(&"src/a.js".to_string()));

        let broken = root.join("src/a.js");
        std::fs::write(&broken, "}}} ((( @@@ %%% ;;\n").unwrap();
        process_fixture_batch(&watcher, &store, &uid, &root, std::slice::from_ref(&broken));
        assert!(
            !file_paths(&store).contains(&"src/a.js".to_string()),
            "an unparsable save must drop the File node, not keep it empty: {:?}",
            file_paths(&store)
        );
        assert!(store.symbols_in_file("src/a.js").unwrap().is_empty());

        let partial = root.join("src/b.js");
        std::fs::write(
            &partial,
            "export function partial() { return 1; }\nconst x = (;\n",
        )
        .unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &uid,
            &root,
            std::slice::from_ref(&partial),
        );
        assert!(
            store
                .symbols_in_file("src/b.js")
                .unwrap()
                .iter()
                .any(|symbol| symbol.name == "partial"),
            "a recoverable partial-error save is still published"
        );
    }

    #[test]
    fn directory_event_does_not_mark_manifest_debt() {
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, root) = index_fixture_repo(&dir);
        let db = dir.path().join("graph.lbug");
        let watcher = CodeWatcher::new(&db, &root, "test");
        let src = root.join("src");
        assert!(src.is_dir());
        process_fixture_batch(&watcher, &store, &uid, &root, &[src]);
        assert!(
            crate::manifest::manifest_debt_revision(&db)
                .unwrap()
                .is_none(),
            "a source-directory event is not a package-manifest edit"
        );
    }

    #[test]
    fn release_code_watcher_ignores_excluded_and_gitignored_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, root) = index_fixture_repo(&dir);
        let db = dir.path().join("graph.lbug");
        let watcher = CodeWatcher::new(&db, &root, "test");
        let ignored = root.join("node_modules/dep/package.json");
        std::fs::create_dir_all(ignored.parent().unwrap()).unwrap();
        std::fs::write(&ignored, "{}").unwrap();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &uid, &root, &[ignored]),
            WatchBatchOutcome::Unchanged
        ));
        let status = std::process::Command::new("git")
            .args(["init", "--template="])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(status.status.success());
        std::fs::write(root.join(".gitignore"), "package.json\n").unwrap();
        let path = root.join("package.json");
        std::fs::write(&path, "{}").unwrap();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &uid, &root, &[path]),
            WatchBatchOutcome::Unchanged
        ));
        assert!(
            crate::manifest::manifest_debt_revision(&db)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn directory_events_reconcile_moves_deletions_and_prefix_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::create_dir(root.join("src2")).unwrap();
        std::fs::write(root.join("src2/control.js"), "export function control() {}").unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("src2/control.js")],
        );
        std::fs::rename(root.join("src"), root.join("nested.js")).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[
                root.join("src"),
                root.join("nested.js"),
                root.join("nested.js/a.js"),
            ],
        );
        let paths: HashSet<_> = store
            .list_files_by_repo(&r_uid)
            .unwrap()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(
            paths,
            HashSet::from([
                "nested.js/a.js".into(),
                "nested.js/b.js".into(),
                "nested.js/c.js".into(),
                "src2/control.js".into()
            ])
        );
        std::fs::write(
            root.join("nested.js/a.js"),
            "export function helper() { return 9; }",
        )
        .unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("nested.js/a.js")],
        );
        assert_eq!(
            store
                .lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .iter()
                .filter(|s| s.name == "helper")
                .count(),
            1
        );
        std::fs::remove_dir_all(root.join("nested.js")).unwrap();
        process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join("nested.js")]);
        assert_eq!(
            store
                .list_files_by_repo(&r_uid)
                .unwrap()
                .into_iter()
                .map(|(_, p)| p)
                .collect::<Vec<_>>(),
            vec!["src2/control.js"]
        );
    }

    #[test]
    fn directory_events_move_out_and_in_respect_exclusions_and_nested_sources() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let config: crate::InstanceConfig = serde_json::from_value(serde_json::json!({
            "instance_id":"test", "repos":[{"url":format!("file://{}",root.display()),"exclude":["returned/b.js"]}],
            "snapshot_storage":{"backend":"local","path":"/tmp"}, "workspace":{"backend":"local","path":"/tmp"},
            "inference":{"endpoint":"","embedding_model":"","summary_model":""}, "git":{"credential_method":"ssh"}
        })).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test")
            .with_instance_config(Some(Arc::new(config)));
        let outside = dir.path().join("outside");
        std::fs::rename(root.join("src"), &outside).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("src"), outside.clone()],
        );
        assert!(store.list_files_by_repo(&r_uid).unwrap().is_empty());
        std::fs::create_dir(outside.join("inner")).unwrap();
        std::fs::write(outside.join("inner/new.js"), "export function nested() {}").unwrap();
        std::fs::rename(&outside, root.join("returned")).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("returned"), root.join("returned/inner")],
        );
        let paths: HashSet<_> = store
            .list_files_by_repo(&r_uid)
            .unwrap()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert_eq!(
            paths,
            HashSet::from([
                "returned/a.js".into(),
                "returned/c.js".into(),
                "returned/inner/new.js".into()
            ])
        );
    }

    #[test]
    fn ignored_build_subtree_events_do_not_publish_empty_batches() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::create_dir(root.join("target")).unwrap();
        // nw-652: what cargo actually leaves in every build directory. Without
        // a marker or a manifest beside it, `target/` is source and SHOULD
        // publish — see `source_target_dir_events_publish_without_a_manifest`.
        std::fs::write(
            root.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(root.join("target/generated.rs"), "fn generated() {}").unwrap();
        assert!(matches!(
            process_fixture_batch(
                &watcher,
                &store,
                &r_uid,
                &root,
                &[root.join("target"), root.join("target/generated.rs")]
            ),
            WatchBatchOutcome::Unchanged
        ));
    }

    /// nw-652: the watcher's per-file route filters with `accepts_path`, which
    /// never consults gitignore — so it, not the walk, is where a name-only
    /// `target` rule did its damage on every save. A ballistics app's
    /// `src/screens/target/` has no build manifest beside it and must publish;
    /// the same edit beside a `Cargo.toml` is build output and must not.
    #[test]
    fn source_target_dir_events_publish_without_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::create_dir_all(root.join("src/screens/target")).unwrap();
        let screen = root.join("src/screens/target/TargetEditMode.js");
        std::fs::write(&screen, "export function TargetEditMode() { return 1; }\n").unwrap();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &r_uid, &root, &[screen]),
            WatchBatchOutcome::Published { .. }
        ));
        let files = store.list_files_by_repo(&r_uid).unwrap();
        assert!(
            files
                .iter()
                .any(|(_, path)| path == "src/screens/target/TargetEditMode.js"),
            "a source `target/` must reach the graph through the watcher: {files:?}"
        );

        std::fs::write(
            root.join("src/screens/Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/screens/target/built.js"),
            "export const built = 1;\n",
        )
        .unwrap();
        let outcome = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("src/screens/target/built.js")],
        );
        assert!(
            matches!(outcome, WatchBatchOutcome::Unchanged),
            "an excluded build file must not publish a batch: {outcome:?}"
        );
        let files = store.list_files_by_repo(&r_uid).unwrap();
        assert!(
            !files
                .iter()
                .any(|(_, path)| path == "src/screens/target/built.js"),
            "a `target/` beside a Cargo.toml is build output and must stay out: \
             {outcome:?} {files:?}"
        );
    }

    #[test]
    fn directory_replaced_by_regular_file_retracts_descendants() {
        for target in ["src", "folder.js"] {
            let dir = tempfile::tempdir().unwrap();
            let (store, r_uid, root) = index_fixture_repo(&dir);
            let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
            if target != "src" {
                std::fs::rename(root.join("src"), root.join(target)).unwrap();
                process_fixture_batch(
                    &watcher,
                    &store,
                    &r_uid,
                    &root,
                    &[root.join("src"), root.join(target)],
                );
            }
            std::fs::remove_dir_all(root.join(target)).unwrap();
            std::fs::write(root.join(target), "export function replacement() {}").unwrap();
            let outcome =
                process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join(target)]);
            assert!(matches!(outcome, WatchBatchOutcome::Published { .. }));
            let files = store.list_files_by_repo(&r_uid).unwrap();
            assert!(files.iter().all(|(_, path)| path == target));
            assert_eq!(files.len(), usize::from(target.ends_with(".js")));
        }
    }

    #[test]
    fn file_replaced_by_directory_retracts_exact_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::remove_file(root.join("src/a.js")).unwrap();
        std::fs::create_dir(root.join("src/a.js")).unwrap();
        std::fs::write(
            root.join("src/a.js/new.js"),
            "export function replacement() {}",
        )
        .unwrap();
        process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join("src/a.js")]);
        assert!(store.symbols_in_file("src/a.js").unwrap().is_empty());
        assert!(
            !store
                .list_files_by_repo(&r_uid)
                .unwrap()
                .iter()
                .any(|(_, p)| p == "src/a.js")
        );
        assert!(!store.symbols_in_file("src/a.js/new.js").unwrap().is_empty());
    }

    #[test]
    fn removed_spec_only_directory_retracts_declared_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, _, root) = index_contract_fixture(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::create_dir(root.join("specs")).unwrap();
        std::fs::rename(root.join("openapi.yaml"), root.join("specs/openapi.yaml")).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("openapi.yaml"), root.join("specs")],
        );
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .any(|c| c.source_path == "specs/openapi.yaml")
        );
        std::fs::rename(root.join("specs"), dir.path().join("outside-specs")).unwrap();
        process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join("specs")]);
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .all(|c| c.source_path != "specs/openapi.yaml")
        );
    }

    #[test]
    fn directory_move_repairs_unchanged_callers_and_matches_fresh_graph() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::write(
            root.join("caller.js"),
            "import { helper } from './src/a.js'; export function caller() { return helper(); }",
        )
        .unwrap();
        process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join("caller.js")]);
        let caller = uid_of(&store, &r_uid, "caller");
        assert!(
            store
                .callees_of(&caller)
                .unwrap()
                .iter()
                .any(|s| s.name == "helper")
        );
        std::fs::rename(root.join("src"), root.join("moved")).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("src"), root.join("moved")],
        );
        let (_, fresh) = crate::index::index_directory_in_memory(
            &root,
            "test",
            &format!("file://{}", root.display()),
            "fresh",
        )
        .unwrap();
        let topology = |db: &GraphStore| {
            db.load_typed_edges()
                .unwrap()
                .into_iter()
                .map(|(a, b, kind, _, _)| (a, b, kind))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(topology(&store), topology(&fresh));
        let symbols = |db: &GraphStore| {
            db.lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .into_iter()
                .map(|s| (s.uid, s.file_path, s.name))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(symbols(&store), symbols(&fresh));
    }

    /// nw-113 (watcher parity). A watcher batch resolves the saved file on
    /// its own before re-resolving cross-file edges, so the imported file is
    /// absent from that pass. The same-file CALLS edge to a block-local
    /// callable that shadows an import must survive the batch, matching a
    /// fresh index of the same tree.
    #[test]
    fn watcher_keeps_same_file_call_to_block_local_that_shadows_an_import() {
        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        std::fs::write(
            repo_root.join("lib.ts"),
            "export function sendPacket(): number { return 7; }\n",
        )
        .unwrap();
        let lexical = |value: u32| {
            format!(
                "import {{sendPacket}} from \"./lib\";\nexport function lexicalCaller() {{\n  {{\n    const sendPacket = () => {value};\n    sendPacket();\n  }}\n  return sendPacket();\n}}\n"
            )
        };
        std::fs::write(repo_root.join("lexical.ts"), lexical(42)).unwrap();
        // A nested `function` declaration shadows the import the same way.
        let nested = |value: u32| {
            format!(
                "import {{sendPacket}} from \"./lib\";\nexport function nestedCaller() {{\n  function sendPacket() {{ return {value}; }}\n  return sendPacket();\n}}\n"
            )
        };
        std::fs::write(repo_root.join("nested.ts"), nested(1)).unwrap();
        let root = std::fs::canonicalize(&repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "sha1").unwrap();
        let block_local = store
            .symbols_in_file("lexical.ts")
            .unwrap()
            .into_iter()
            .find(|s| s.name == "sendPacket" && s.start_line == 4)
            .expect("block-local sendPacket should be indexed")
            .uid;
        let lexical_caller = uid_of(&store, &r_uid, "lexicalCaller");
        let calls_block_local = |db: &GraphStore| {
            db.callees_with_edge_types_of(&lexical_caller)
                .unwrap()
                .iter()
                .any(|(s, kind)| s.uid == block_local && kind == "CALLS")
        };
        assert!(calls_block_local(&store), "precondition: index binds it");

        std::fs::write(root.join("lexical.ts"), lexical(43)).unwrap();
        std::fs::write(root.join("nested.ts"), nested(2)).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("lexical.ts"), root.join("nested.ts")],
        );
        assert!(
            calls_block_local(&store),
            "the watcher batch dropped lexicalCaller -> block-local sendPacket"
        );
        let nested_local = store
            .symbols_in_file("nested.ts")
            .unwrap()
            .into_iter()
            .find(|s| s.name == "sendPacket")
            .expect("nested sendPacket should be indexed")
            .uid;
        assert!(
            store
                .callees_with_edge_types_of(&uid_of(&store, &r_uid, "nestedCaller"))
                .unwrap()
                .iter()
                .any(|(s, kind)| s.uid == nested_local && kind == "CALLS"),
            "the watcher batch dropped nestedCaller -> nested sendPacket"
        );

        let (_, fresh) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
        let topology = |db: &GraphStore| {
            db.load_typed_edges()
                .unwrap()
                .into_iter()
                .map(|(a, b, kind, _, _)| (a, b, kind))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(topology(&store), topology(&fresh));
    }

    /// nw-787 / nw-789 (watcher parity). Each shape imports `f` from a
    /// sibling file, which a watcher pass resolves alone (the import is
    /// unresolved there) while a fresh index resolves it. Both must agree:
    /// an invisible nested `f` (F1, F2, F4, S4) or a method `f` (F3) yields
    /// to the import, and a visible one (S3, F6, F7, the caller's own beside
    /// a sibling's homonym, a hoisted call) shadows it.
    #[test]
    fn watcher_scopes_nested_functions_like_a_fresh_index() {
        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        std::fs::write(
            repo_root.join("lib.ts"),
            "export function f(): number { return 7; }\n",
        )
        .unwrap();
        // (file, body, caller, the line of the expected same-file `f` in the
        // body, or `None` for lib's `f`). The import adds one line.
        let shapes: [(&str, &str, &str, Option<u32>); 10] = [
            (
                "f1.ts",
                "function outer() {\n  function h() {\n    function f() { return 1; }\n  }\n  function g() {\n    return f();\n  }\n}\n",
                "g",
                None,
            ),
            (
                "f2.ts",
                "function g() {\n  const cb = () => {\n    function f() { return 1; }\n  };\n  return f();\n}\n",
                "g",
                None,
            ),
            (
                "f3.ts",
                "class C {\n  f() { return 1; }\n  m() {\n    return f();\n  }\n}\n",
                "m",
                None,
            ),
            (
                "f4.ts",
                "function g() {\n  {\n    function f() { return 1; }\n  }\n  return f();\n}\n",
                "g",
                None,
            ),
            (
                "s3.ts",
                "function g() {\n  function f() { return 1; }\n  return f();\n}\n",
                "g",
                Some(2),
            ),
            (
                "s4.ts",
                "function h() {\n  function f() {}\n}\nfunction g() {\n  return f();\n}\n",
                "g",
                None,
            ),
            (
                "f6.ts",
                "function outer() {\n  function f() { return 1; }\n  function g() {\n    return f();\n  }\n}\n",
                "g",
                Some(2),
            ),
            (
                "f7.ts",
                "class C {\n  m() {\n    function f() { return 1; }\n    return f();\n  }\n}\n",
                "m",
                Some(3),
            ),
            (
                "sib.ts",
                "function h() {\n  function f() { return 1; }\n  return 0;\n}\nfunction g() {\n  function f() { return 2; }\n  return f();\n}\n",
                "g",
                Some(6),
            ),
            (
                "hoist.ts",
                "function g() {\n  const x = f();\n  function f() { return 1; }\n  return x;\n}\n",
                "g",
                Some(3),
            ),
        ];
        let write_all = |edit: u32| {
            for (file, body, _, _) in &shapes {
                std::fs::write(
                    repo_root.join(file),
                    format!("import {{ f }} from \"./lib\";\n{body}// edit {edit}\n"),
                )
                .unwrap();
            }
        };
        write_all(0);
        let root = std::fs::canonicalize(&repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "sha1").unwrap();
        // (file, caller) -> the (file, line) of each `f` it calls.
        let f_calls = |db: &GraphStore, file: &str, caller: &str| {
            let caller = db
                .symbols_in_file(file)
                .unwrap()
                .into_iter()
                .find(|s| s.name == caller)
                .unwrap_or_else(|| panic!("{file}: {caller} should be indexed"))
                .uid;
            let mut found: Vec<(String, u32)> = db
                .callees_with_edge_types_of(&caller)
                .unwrap()
                .into_iter()
                .filter(|(s, kind)| s.name == "f" && kind == "CALLS")
                .map(|(s, _)| (s.file_path, s.start_line))
                .collect();
            found.sort();
            found
        };
        let check = |db: &GraphStore, pass: &str| {
            let mut failures = Vec::new();
            for (file, _, caller, expected) in &shapes {
                let want = match expected {
                    Some(line) => vec![(file.to_string(), line + 1)],
                    None => vec![("lib.ts".to_string(), 1)],
                };
                let got = f_calls(db, file, caller);
                if got != want {
                    failures.push(format!("{pass} {file}: want {want:?}, got {got:?}"));
                }
            }
            failures
        };
        let mut failures = check(&store, "index");

        write_all(1);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        let paths: Vec<PathBuf> = shapes.iter().map(|(file, ..)| root.join(file)).collect();
        process_fixture_batch(&watcher, &store, &r_uid, &root, &paths);
        failures.extend(check(&store, "watcher"));
        assert!(failures.is_empty(), "{failures:#?}");

        let (_, fresh) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
        let topology = |db: &GraphStore| {
            db.load_typed_edges()
                .unwrap()
                .into_iter()
                .map(|(a, b, kind, _, _)| (a, b, kind))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(topology(&store), topology(&fresh));
    }

    #[test]
    fn directory_move_rebuilds_mixed_controller_and_spec_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        std::fs::create_dir(root.join("group")).unwrap();
        for file in ["openapi.yaml", "ItemsController.java"] {
            std::fs::rename(root.join(file), root.join("group").join(file)).unwrap();
        }
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[
                root.join("openapi.yaml"),
                root.join("ItemsController.java"),
                root.join("group"),
            ],
        );
        std::fs::rename(root.join("group"), root.join("renamed")).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("group"), root.join("renamed")],
        );
        let (_, fresh) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
        let contracts = |db: &GraphStore| {
            db.list_contracts(Some(&r_uid))
                .unwrap()
                .into_iter()
                .map(|c| (c.uid, c.source_path))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(contracts(&store), contracts(&fresh));
        assert_eq!(
            store.list_implemented_contract_uids().unwrap(),
            fresh.list_implemented_contract_uids().unwrap()
        );
        assert!(
            store
                .symbols_in_file("group/ItemsController.java")
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .symbols_in_file("renamed/ItemsController.java")
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_directory_rename_then_edit_has_one_live_symbol_and_drains() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let store = Arc::new(store);
        let observed = store.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (changed_tx, changed_rx) = std::sync::mpsc::channel();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test")
            .with_debounce_ms(100)
            .with_ready_signal(ready_tx);
        let stop = watcher.shutdown_handle();
        let handle = std::thread::spawn(move || {
            watcher.run_with_store(
                store,
                Some(Box::new(move || {
                    let _ = changed_tx.send(());
                })),
            )
        });
        let result = (|| -> anyhow::Result<()> {
            ready_rx.recv_timeout(Duration::from_secs(10))?;
            std::fs::rename(root.join("src"), root.join("moved"))?;
            changed_rx.recv_timeout(Duration::from_secs(15))?;
            anyhow::ensure!(
                observed.symbols_in_file("src/a.js")?.is_empty(),
                "stale old symbols after move"
            );
            anyhow::ensure!(
                observed.symbols_in_file("moved/a.js")?.len() == 1,
                "moved source absent"
            );
            std::fs::write(
                root.join("moved/a.js"),
                "export function helper() { return 99; }",
            )?;
            changed_rx.recv_timeout(Duration::from_secs(15))?;
            anyhow::ensure!(
                observed
                    .lookup_symbols_by_repo(&r_uid)?
                    .iter()
                    .filter(|s| s.name == "helper")
                    .count()
                    == 1,
                "duplicate symbol after edit"
            );
            Ok(())
        })();
        stop.stop();
        handle.join().unwrap().unwrap();
        result.unwrap();
        let before = observed.lookup_symbols_by_repo(&r_uid).unwrap().len();
        std::fs::write(
            root.join("moved/after_stop.js"),
            "export function late() {}",
        )
        .unwrap();
        assert_eq!(
            observed.lookup_symbols_by_repo(&r_uid).unwrap().len(),
            before
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_events_do_not_follow_external_symlinks_or_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret.js"), "export function secret() {}").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[
                root.join("link"),
                root.join("link/secret.js"),
                root.join("../outside/secret.js"),
            ],
        );
        assert!(
            !store
                .lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "secret")
        );
        assert_eq!(store.list_files_by_repo(&r_uid).unwrap().len(), 3);
    }

    #[test]
    fn watcher_configured_excludes_remove_stale_rows_and_never_reintroduce_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root) = index_fixture_repo(&dir);
        let config: crate::InstanceConfig = serde_json::from_value(serde_json::json!({
            "instance_id":"test", "repos":[{"url":format!("file://{}",root.display()),"exclude":["src/a.js"]}],
            "snapshot_storage":{"backend":"local","path":"/tmp"}, "workspace":{"backend":"local","path":"/tmp"},
            "inference":{"endpoint":"","embedding_model":"","summary_model":""}, "git":{"credential_method":"ssh"}
        })).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test")
            .with_instance_config(Some(Arc::new(config)));
        let path = root.join("src/a.js");
        for (iteration, source) in [
            "export function hidden_one() {}",
            "export function hidden_two() {}",
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&path, source).unwrap();
            let generation = store.graph_generation();
            let outcome =
                process_fixture_batch(&watcher, &store, &r_uid, &root, std::slice::from_ref(&path));
            if iteration == 0 {
                assert!(matches!(outcome, WatchBatchOutcome::Published { .. }));
                assert!(store.graph_generation() > generation);
            } else {
                assert!(matches!(outcome, WatchBatchOutcome::Unchanged));
                assert_eq!(store.graph_generation(), generation);
            }
            assert!(store.symbols_in_file("src/a.js").unwrap().is_empty());
            assert!(!store.symbols_in_file("src/b.js").unwrap().is_empty());
        }
        std::fs::remove_file(&path).unwrap();
        process_fixture_batch(&watcher, &store, &r_uid, &root, std::slice::from_ref(&path));
        assert!(store.symbols_in_file("src/a.js").unwrap().is_empty());
    }

    #[test]
    fn watch_rename_into_minified_policy_removes_stale_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, canonical_root) = index_fixture_repo(&dir);
        let old_path = canonical_root.join("src/a.js");
        let minified_path = canonical_root.join("src/a.min.js");
        std::fs::rename(&old_path, &minified_path).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &canonical_root, "test");

        let outcome = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &canonical_root,
            &[old_path, minified_path],
        );
        assert!(matches!(outcome, WatchBatchOutcome::Published { .. }));
        assert!(
            store
                .lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .iter()
                .all(|symbol| symbol.name != "helper"),
            "a policy-excluded rename must not leave stale source coverage"
        );
    }

    /// Write `files` under a fresh repo dir, index it in memory, and return
    /// the store, repo uid, canonical root and `file://` url.
    fn index_files(
        dir: &tempfile::TempDir,
        files: &[(&str, String)],
    ) -> (GraphStore, String, PathBuf, String) {
        let repo_root = dir.path().join("repo");
        for (rel, body) in files {
            let path = repo_root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let root = std::fs::canonicalize(&repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "sha1").unwrap();
        (store, r_uid, root, repo_url)
    }

    /// Edge topology keyed by endpoints and kind, as a multiset so a
    /// duplicated re-insert is caught too.
    fn edge_multiset(
        db: &GraphStore,
    ) -> std::collections::BTreeMap<(String, String, String), usize> {
        let mut out = std::collections::BTreeMap::new();
        for (a, b, kind, _, _) in db.load_typed_edges().unwrap() {
            *out.entry((a, b, kind)).or_insert(0) += 1;
        }
        out
    }

    fn assert_matches_fresh(store: &GraphStore, root: &Path, repo_url: &str, what: &str) {
        let (_, fresh) =
            crate::index::index_directory_in_memory(root, "test", repo_url, "fresh").unwrap();
        let (live, fresh) = (edge_multiset(store), edge_multiset(&fresh));
        let missing: Vec<_> = fresh
            .iter()
            .filter(|(k, n)| live.get(*k) != Some(n))
            .collect();
        let extra: Vec<_> = live
            .iter()
            .filter(|(k, n)| fresh.get(*k) != Some(n))
            .collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{what}: watcher differs from fresh\nmissing/miscounted: {missing:#?}\nextra: {extra:#?}"
        );
    }

    /// Edges with their kind and evidence kinds, as a multiset, so a
    /// `type_aware` edge downgraded to `same_file` is a difference too.
    fn edge_evidence_multiset(
        db: &GraphStore,
    ) -> std::collections::BTreeMap<(String, String, String, String), usize> {
        let mut out = std::collections::BTreeMap::new();
        for (a, b, kind, _, evidence) in db.load_typed_edges().unwrap() {
            *out.entry((a, b, kind, evidence)).or_insert(0) += 1;
        }
        out
    }

    /// nw-113 final watch parity P1: a watcher pass over a file with a class
    /// keeps every MEMBER_OF edge and the `type_aware` `this.m()` /
    /// `self.m()` calls, exactly as a fresh index has them (JS, TS, Python).
    #[test]
    fn watcher_keeps_member_of_and_type_aware_edges_of_an_edited_class() {
        for (path, body) in [
            (
                "a.js",
                "class A {\n  constructor() {\n    this.x = 1;\n  }\n  run() {\n    return this.go();\n  }\n  go() {\n    return 1;\n  }\n}\nexport default A;\n",
            ),
            (
                "b.ts",
                "export class B {\n  run() {\n    return this.go();\n  }\n  go() {\n    return 1;\n  }\n}\n",
            ),
            (
                "c.py",
                "class A:\n    def run(self):\n        return self.go()\n\n    def go(self):\n        return 1\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (store, r_uid, root, repo_url) = index_files(&dir, &[(path, body.to_string())]);
            let before = edge_evidence_multiset(&store);
            assert!(
                before.keys().any(|(_, _, kind, _)| kind == "MEMBER_OF"),
                "{path}: precondition: the index has MEMBER_OF: {before:#?}"
            );
            let file = root.join(path);
            let comment = if path.ends_with(".py") { "# e" } else { "// e" };
            std::fs::write(&file, format!("{comment}\n{body}")).unwrap();
            let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
            process_fixture_batch(&watcher, &store, &r_uid, &root, &[file]);
            let (_, fresh) =
                crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
            let (live, fresh) = (
                edge_evidence_multiset(&store),
                edge_evidence_multiset(&fresh),
            );
            assert_eq!(live, fresh, "{path}: watcher differs from fresh");
        }
    }

    /// Post-#515 QA (watcher graph parity). A watcher batch publishes the
    /// graph a fresh full index of the same tree has, on a repository
    /// indexed on disk so the dependency and parse-cache sidecars drive the
    /// filtered resolution:
    ///
    /// - `test_engine` reaches `Engine` / `start` / `run` through the
    ///   `pkg/__init__.py` re-export (the watcher used to drop these: its
    ///   unchanged files had no references, so the barrel never forwarded);
    /// - `service.go()` in an unchanged importer keeps its `type_aware`
    ///   member-call edge into an edited class (no type environments used to
    ///   reach the re-resolution);
    /// - one multi-file batch touches the re-export target (line-shifted, so
    ///   every inbound edge is re-keyed), the test module, every service
    ///   module and half their importers.
    ///
    /// A second batch then runs on the dependency rows the first one wrote.
    #[test]
    fn watcher_batch_matches_a_full_index_through_reexports_and_member_calls() {
        const SERVICES: usize = 24;
        let engine = "class Engine:\n    def start(self):\n        return self.run()\n\n    def run(self):\n        return 1\n";
        let test_core = "from pkg import Engine\n\n\ndef test_engine():\n    engine = Engine()\n    engine.start()\n    return engine.run()\n";
        let mut files: Vec<(String, String)> = vec![
            (
                "pkg/__init__.py".into(),
                "from .engine import Engine\n".into(),
            ),
            ("pkg/engine.py".into(), engine.into()),
            ("tests/test_core.py".into(), test_core.into()),
        ];
        for i in 0..SERVICES {
            files.push((
                format!("pkg/svc_{i}.py"),
                format!(
                    "from pkg import Engine\n\n\nclass Service{i}:\n    def go(self):\n        engine = Engine()\n        return engine.start()\n"
                ),
            ));
            files.push((
                format!("app/use_{i}.py"),
                format!(
                    "from pkg.svc_{i} import Service{i}\n\n\ndef use_{i}():\n    service = Service{i}()\n    return service.go()\n"
                ),
            ));
        }
        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        for (rel, body) in &files {
            let path = repo_root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let root = std::fs::canonicalize(&repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
        let db_path = dir.path().join("graph.lbug");
        crate::index::index_directory(&root, &db_path, "test", &repo_url, "sha1").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();

        let callees = |db: &GraphStore, name: &str| -> HashSet<String> {
            db.callees_of(&uid_of(db, &r_uid, name))
                .unwrap()
                .into_iter()
                .map(|symbol| symbol.name)
                .collect()
        };
        let through_barrel = callees(&store, "test_engine");
        assert!(
            through_barrel.contains("start") && through_barrel.contains("run"),
            "precondition: the index binds test_engine through pkg/__init__.py: {through_barrel:?}"
        );
        assert!(
            callees(&store, "use_1").contains("go"),
            "precondition: the index binds service.go()"
        );

        let assert_fresh = |db: &GraphStore, what: &str| {
            let (_, fresh) =
                crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
            let (live, fresh) = (edge_evidence_multiset(db), edge_evidence_multiset(&fresh));
            let missing: Vec<_> = fresh
                .iter()
                .filter(|(key, n)| live.get(*key) != Some(n))
                .collect();
            let extra: Vec<_> = live
                .iter()
                .filter(|(key, n)| fresh.get(*key) != Some(n))
                .collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "{what}: watcher differs from a full index\nmissing/miscounted: {missing:#?}\nextra: {extra:#?}"
            );
        };

        let mut batch = vec![root.join("pkg/engine.py"), root.join("tests/test_core.py")];
        std::fs::write(root.join("pkg/engine.py"), format!("# shifted\n{engine}")).unwrap();
        std::fs::write(
            root.join("tests/test_core.py"),
            format!("{test_core}# touch\n"),
        )
        .unwrap();
        for i in 0..SERVICES {
            let mut touched = vec![format!("pkg/svc_{i}.py")];
            if i % 2 == 0 {
                touched.push(format!("app/use_{i}.py"));
            }
            for rel in touched {
                let path = root.join(&rel);
                let body = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, format!("{body}# touch\n")).unwrap();
                batch.push(path);
            }
        }
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let outcome = process_fixture_batch(&watcher, &store, &r_uid, &root, &batch);
        assert!(
            matches!(outcome, WatchBatchOutcome::Published { .. }),
            "the multi-file batch publishes"
        );
        assert_eq!(
            callees(&store, "test_engine"),
            through_barrel,
            "test_engine keeps its edges through the pkg/__init__.py re-export"
        );
        assert_fresh(&store, "multi-file batch");

        // Only the re-export target changes now: its importers are found
        // through the rows the first batch recorded.
        std::fs::write(
            root.join("pkg/engine.py"),
            format!("# shifted\n# again\n{engine}"),
        )
        .unwrap();
        let outcome = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &root,
            &[root.join("pkg/engine.py")],
        );
        assert!(matches!(outcome, WatchBatchOutcome::Published { .. }));
        assert_fresh(&store, "re-export target edited again");
    }

    /// A graphed file the batch cannot re-parse as the graph holds it (no
    /// parse-cache entry, and its disk content has moved on while its own
    /// event is still queued) keeps the edges into it and out of it through
    /// a batch that re-resolves its importer. Both the filtered resolution
    /// (dependency rows present) and the unfiltered one (rows missing) are
    /// covered; then the file's own batch brings the graph to a full index.
    #[test]
    fn watcher_batch_keeps_edges_of_a_file_it_cannot_reparse() {
        let files = [
            ("pkg/__init__.py", "__all__ = []\n".to_string()),
            ("pkg/h.py", "def h_fn():\n    return 3\n".to_string()),
            (
                "pkg/p.py",
                "from pkg.h import h_fn\n\n\ndef p_fn():\n    return h_fn()\n".to_string(),
            ),
            ("pkg/c.py", "def c_fn():\n    return 2\n".to_string()),
            (
                "app/a.py",
                "from pkg.p import p_fn\nfrom pkg.c import c_fn\n\n\ndef a_fn():\n    return p_fn() + c_fn()\n"
                    .to_string(),
            ),
        ];
        for drop_dependency_rows in [false, true] {
            let what = if drop_dependency_rows {
                "unfiltered"
            } else {
                "filtered"
            };
            let dir = tempfile::tempdir().unwrap();
            let repo_root = dir.path().join("repo");
            for (rel, body) in &files {
                let path = repo_root.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            }
            let root = std::fs::canonicalize(&repo_root).unwrap();
            let repo_url = format!("file://{}", root.display());
            let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
            let db_path = dir.path().join("graph.lbug");
            crate::index::index_directory(&root, &db_path, "test", &repo_url, "sha1").unwrap();
            let store = GraphStore::open_or_create(&db_path).unwrap();
            let calls = |db: &GraphStore, from: &str, to: &str| {
                db.callees_of(&uid_of(db, &r_uid, from))
                    .unwrap()
                    .iter()
                    .any(|symbol| symbol.name == to)
            };
            assert!(
                calls(&store, "a_fn", "p_fn")
                    && calls(&store, "a_fn", "c_fn")
                    && calls(&store, "p_fn", "h_fn"),
                "precondition: the index binds a_fn -> p_fn, c_fn and p_fn -> h_fn"
            );

            // A cold parse cache, and (second pass) no dependency rows.
            let cache = crate::sidecar_path(&db_path, ".parsed_cache.bin");
            let _ = std::fs::remove_file(crate::parsed_cache::log_path(&cache));
            let _ = std::fs::remove_file(&cache);
            if drop_dependency_rows {
                std::fs::remove_file(crate::sidecar_path(&db_path, ".resolution_deps.bin"))
                    .unwrap();
            }
            // p.py moves past the graph; its event is not in this batch.
            let p_body = format!("{}\n\ndef p_new():\n    return 4\n", files[2].1);
            std::fs::write(root.join("pkg/p.py"), &p_body).unwrap();
            // c.py line-shifts, so a.py is re-resolved.
            std::fs::write(root.join("pkg/c.py"), format!("# shifted\n{}", files[3].1)).unwrap();

            let watcher = CodeWatcher::new(&db_path, &root, "test");
            let outcome =
                process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join("pkg/c.py")]);
            assert!(
                matches!(outcome, WatchBatchOutcome::Published { .. }),
                "{what}: the batch publishes"
            );
            assert!(
                calls(&store, "a_fn", "c_fn"),
                "{what}: the edge into the changed file is rebuilt"
            );
            assert!(
                calls(&store, "a_fn", "p_fn"),
                "{what}: the edge into the file the batch could not re-parse survives"
            );
            assert!(
                calls(&store, "p_fn", "h_fn"),
                "{what}: that file's own edge survives"
            );

            let outcome =
                process_fixture_batch(&watcher, &store, &r_uid, &root, &[root.join("pkg/p.py")]);
            assert!(matches!(outcome, WatchBatchOutcome::Published { .. }));
            let (_, fresh) =
                crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
            assert_eq!(
                edge_evidence_multiset(&store),
                edge_evidence_multiset(&fresh),
                "{what}: after the file's own batch the graph is a full index's"
            );
        }
    }

    /// The two barrel shapes: a local re-export and a `from` re-export.
    const BARRELS: [&str; 2] = [
        "import { WithTheme } from './WithTheme';\nexport default WithTheme;\n",
        "export { default } from './WithTheme';\n",
    ];

    fn barrel_fixture(barrel: &str) -> Vec<(&'static str, String)> {
        vec![
            (
                "lib/withTheme/WithTheme.js",
                "export function WithTheme(C) { return C; }\nexport default WithTheme;\n".into(),
            ),
            ("lib/withTheme/index.js", barrel.into()),
            (
                "app/Title.js",
                "import withTheme from '../lib/withTheme';\nexport function Title() { return withTheme(1); }\nexport default withTheme(Title);\n".into(),
            ),
        ]
    }

    /// nw-113 batch C (O1a). An edited file's outgoing edges through an
    /// unchanged default-re-exporting barrel survive its watcher batch.
    #[test]
    fn watcher_keeps_edited_files_edges_through_a_default_barrel() {
        for barrel in BARRELS {
            let dir = tempfile::tempdir().unwrap();
            let (store, r_uid, root, repo_url) = index_files(&dir, &barrel_fixture(barrel));
            let title = uid_of(&store, &r_uid, "Title");
            assert!(
                store
                    .callees_of(&title)
                    .unwrap()
                    .iter()
                    .any(|s| s.name == "WithTheme"),
                "precondition: the index binds Title -> WithTheme through the barrel"
            );
            let body = std::fs::read_to_string(root.join("app/Title.js")).unwrap();
            std::fs::write(root.join("app/Title.js"), format!("{body}// edit\n")).unwrap();
            let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
            process_fixture_batch(
                &watcher,
                &store,
                &r_uid,
                &root,
                &[root.join("app/Title.js")],
            );
            assert_matches_fresh(&store, &root, &repo_url, "edited importer of a barrel");
        }
    }

    /// nw-113 batch C (O1b). Inbound edges that reach a line-shifted file
    /// through an unchanged barrel are restored by the watcher batch.
    #[test]
    fn watcher_restores_inbound_barrel_edges_to_a_line_shifted_file() {
        for barrel in BARRELS {
            let dir = tempfile::tempdir().unwrap();
            let (store, r_uid, root, repo_url) = index_files(&dir, &barrel_fixture(barrel));
            let hub = root.join("lib/withTheme/WithTheme.js");
            let body = std::fs::read_to_string(&hub).unwrap();
            std::fs::write(&hub, format!("// top\n{body}")).unwrap();
            let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
            process_fixture_batch(&watcher, &store, &r_uid, &root, &[hub]);
            assert_matches_fresh(&store, &root, &repo_url, "line-shifted barrel target");
        }
    }

    /// nw-113 batch C (watch-parity bug 1). 210 HOC files give the hub more
    /// direct dependents (their `<module>` owners) than the transitive cap.
    /// A line shift in the hub must still re-resolve every direct importer:
    /// `D -> WithTheme` survives, and the graph equals a fresh index.
    #[test]
    fn watcher_reresolves_direct_importers_when_the_transitive_cap_trips() {
        let mut files = barrel_fixture(BARRELS[0]);
        files.retain(|(path, _)| *path != "app/Title.js");
        for i in 1..=210 {
            files.push((
                Box::leak(format!("app/T{i}.js").into_boxed_str()),
                format!(
                    "import withTheme from '../lib/withTheme';\n\nfunction T{i}(props) {{\n  return props;\n}}\n\nexport default withTheme(T{i});\n"
                ),
            ));
        }
        files.push((
            "app/D.js",
            "import { WithTheme } from '../lib/withTheme/WithTheme';\nexport function D() { return WithTheme(1); }\n".into(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, root, repo_url) = index_files(&dir, &files);
        let d_calls_hub = |db: &GraphStore| {
            let (d, hub) = (uid_of(db, &r_uid, "D"), uid_of(db, &r_uid, "WithTheme"));
            db.load_typed_edges()
                .unwrap()
                .into_iter()
                .filter(|(a, b, _, _, _)| *a == d && *b == hub)
                .map(|(_, _, kind, _, _)| kind)
                .collect::<std::collections::BTreeSet<_>>()
        };
        let both: std::collections::BTreeSet<String> =
            ["CALLS".to_string(), "IMPORTS".to_string()].into();
        assert_eq!(d_calls_hub(&store), both, "precondition");

        let hub = root.join("lib/withTheme/WithTheme.js");
        let body = std::fs::read_to_string(&hub).unwrap();
        std::fs::write(&hub, format!("// top\n{body}")).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        process_fixture_batch(&watcher, &store, &r_uid, &root, &[hub]);
        assert_eq!(d_calls_hub(&store), both, "D -> WithTheme lost its edges");
        assert_matches_fresh(&store, &root, &repo_url, "hub past the transitive cap");
    }

    /// Regression (CRITICAL — edge loss across watch reindex): a watcher
    /// reindex of a modified file must restore the SAME cross-file edges a
    /// manual incremental index produces — both the file's outgoing edges
    /// and the incoming edges from its dependents. Before this fix the
    /// watcher ran single-file resolution only, so every cross-file
    /// CALLS/IMPORTS edge incident to the re-indexed file was destroyed by
    /// the per-file `DETACH DELETE` and never rebuilt (symbols present,
    /// all edges gone; only `--force` repaired).
    #[test]
    fn watch_reindex_preserves_cross_file_edges() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, canonical_root) = index_fixture_repo(&dir);

        // Sanity: the full index produced both cross-file CALLS edges.
        let alpha_uid = uid_of(&store, &r_uid, "alpha");
        assert!(
            store
                .callees_of(&alpha_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "helper"),
            "fixture must start with alpha→helper"
        );
        assert!(
            store
                .callers_of(&alpha_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "gamma"),
            "fixture must start with gamma→alpha"
        );

        // Modify b.js on disk and run one watcher batch over it.
        std::fs::write(
            canonical_root.join("src/b.js"),
            "import { helper } from './a.js';\nexport function alpha() { return helper() + 2; }\n",
        )
        .unwrap();
        let watcher = CodeWatcher::new(dir.path().join("brain.lbug"), &canonical_root, "test");
        let WatchBatchOutcome::Published {
            files_processed: processed,
        } = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &canonical_root,
            &[canonical_root.join("src/b.js")],
        )
        else {
            panic!("valid watcher batch must publish")
        };
        assert_eq!(processed, 1);

        // THE critical assertions: outgoing (alpha→helper) and incoming
        // (gamma→alpha) cross-file edges survive a watcher reindex —
        // exactly once each (edge insert is CREATE, not MERGE).
        let alpha_uid = uid_of(&store, &r_uid, "alpha");
        let callees = store.callees_of(&alpha_uid).unwrap();
        assert_eq!(
            callees.iter().filter(|s| s.name == "helper").count(),
            1,
            "outgoing cross-file edge alpha→helper must be restored exactly once, got {callees:?}"
        );
        let callers = store.callers_of(&alpha_uid).unwrap();
        assert_eq!(
            callers.iter().filter(|s| s.name == "gamma").count(),
            1,
            "incoming cross-file edge gamma→alpha must be restored exactly once, got {callers:?}"
        );
    }

    /// Regression (symbol deletion on failed reindex): when a watched file
    /// becomes unreadable, its previous symbols must STAY in the graph and
    /// the watch batch must survive. The old code deleted the file's
    /// symbols BEFORE reading it, so a transient read error left the
    /// file's symbols deleted while the file was still on disk — and the
    /// batch failure then killed the whole watcher, so subsequent edits
    /// were never indexed.
    #[test]
    fn watch_reindex_keeps_previous_symbols_when_file_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, canonical_root) = index_fixture_repo(&dir);

        // nw-190: invalid UTF-8 is now decoded lossily and is NOT a read
        // failure, so it can no longer stand in for one. Use genuinely
        // binary content (a NUL byte), which the reader refuses with a
        // typed BinarySource -- the property under test is that a file the
        // reader cannot handle skips before publication and preserves the
        // previously indexed symbols.
        std::fs::write(
            canonical_root.join("src/b.js"),
            b"export function alpha() { return 1; }\n\x00binary",
        )
        .unwrap();
        let watcher = CodeWatcher::new(dir.path().join("brain.lbug"), &canonical_root, "test");
        let WatchBatchOutcome::Skipped { .. } = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &canonical_root,
            &[canonical_root.join("src/b.js")],
        ) else {
            panic!("an unreadable file must skip before publication")
        };
        assert!(
            store
                .lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "alpha"),
            "alpha must stay indexed when its file cannot be re-read"
        );
        // The incoming edge from the untouched dependent survives too.
        let alpha_uid = uid_of(&store, &r_uid, "alpha");
        assert!(
            store
                .callers_of(&alpha_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "gamma"),
            "gamma→alpha edge must survive a failed reindex of b.js"
        );

        // And the watcher keeps working: a later valid save re-indexes.
        std::fs::write(
            canonical_root.join("src/b.js"),
            "import { helper } from './a.js';\nexport function alpha() { return helper() + 3; }\n",
        )
        .unwrap();
        let WatchBatchOutcome::Published {
            files_processed: processed,
        } = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &canonical_root,
            &[canonical_root.join("src/b.js")],
        )
        else {
            panic!("valid retry must publish")
        };
        assert_eq!(processed, 1, "the batch after a failure must re-index");
        let alpha_uid = uid_of(&store, &r_uid, "alpha");
        assert!(
            store
                .callees_of(&alpha_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "helper"),
            "edges are rebuilt once the file is readable again"
        );
    }

    /// Deleting a watched file removes its symbols (and, via DETACH
    /// DELETE, the edges incident to them) — the remove path of
    /// `reindex_paths`.
    #[test]
    fn watch_reindex_removes_symbols_for_deleted_file() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, canonical_root) = index_fixture_repo(&dir);

        std::fs::remove_file(canonical_root.join("src/b.js")).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("brain.lbug"), &canonical_root, "test");
        let WatchBatchOutcome::Published {
            files_processed: processed,
        } = process_fixture_batch(
            &watcher,
            &store,
            &r_uid,
            &canonical_root,
            &[canonical_root.join("src/b.js")],
        )
        else {
            panic!("delete batch must publish")
        };
        assert_eq!(processed, 1);
        assert!(
            !store
                .lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "alpha"),
            "alpha must be removed when b.js is deleted"
        );
        // The untouched files are unaffected.
        assert!(
            store
                .lookup_symbols_by_repo(&r_uid)
                .unwrap()
                .iter()
                .any(|s| s.name == "helper" || s.name == "gamma"),
        );
    }

    #[test]
    fn watcher_reconciles_same_package_call_evidence_when_candidate_files_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(
            root.join("caller.py"),
            "def exercise():\n    return helper()\n",
        )
        .unwrap();
        let helper = "def helper():\n    return 1\n";
        std::fs::write(root.join("a.py"), helper).unwrap();
        std::fs::write(root.join("other/control.py"), helper).unwrap();

        let db = dir.path().join("watch.lbug");
        let url = format!("file://{}", root.display());
        let repo = nestweaver_schema::repo_uid("test", &url);
        crate::index::index_directory(&root, &db, "test", &url, "initial").unwrap();
        let store = GraphStore::open_or_create(&db).unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let caller = nestweaver_schema::symbol_uid(&repo, "caller.py", "exercise", 1);
        let winner = nestweaver_schema::symbol_uid(&repo, "a.py", "helper", 1);
        let assert_call = |count| {
            let calls = |store: &GraphStore| {
                store
                    .load_typed_edges()
                    .unwrap()
                    .into_iter()
                    .filter(|(source, _, kind, _, _)| source == &caller && kind == "CALLS")
                    .collect::<Vec<_>>()
            };
            let (_, fresh) =
                crate::index::index_directory_in_memory(&root, "test", &url, "fresh").unwrap();
            let actual = calls(&store);
            assert_eq!(actual, calls(&fresh), "incremental and fresh CALLS differ");
            if count == 0 {
                assert!(actual.is_empty(), "{actual:?}");
                return;
            }
            let [(_, target, _, confidence, evidence)] = actual.as_slice() else {
                panic!("expected exactly one call: {actual:?}");
            };
            assert_eq!(target, &winner);
            if count == 1 {
                assert!((confidence - 0.35).abs() < 0.000_001);
                assert!(!evidence.contains("same_package_ambiguous"));
            } else {
                assert!((confidence - 0.30).abs() < 0.000_001);
                assert!(evidence.contains(&format!("{count} equally ranked candidate files")));
            }
        };
        assert_call(1);
        for (name, contents, count) in [
            ("b.py", Some(helper), 2),
            ("z.py", Some(helper), 3),
            ("z.py", Some("def something_else():\n    return 1\n"), 2),
            ("b.py", None, 1),
            ("z.py", Some(helper), 2),
            ("z.py", None, 1),
            ("a.py", None, 0),
            ("a.py", Some(helper), 1),
        ] {
            let file = root.join(name);
            match contents {
                Some(text) => std::fs::write(&file, text).unwrap(),
                None => std::fs::remove_file(&file).unwrap(),
            }
            assert!(matches!(
                process_fixture_batch(&watcher, &store, &repo, &root, &[file]),
                WatchBatchOutcome::Published { .. }
            ));
            assert_call(count);
        }
    }

    #[test]
    fn watcher_php_negative_peers_keep_cached_self_method_environment() {
        for cold_cache in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("models.php"), "<?php\nclass First {\n public function ping() {}\n}\nclass Second {\n public function ping() {}\n public function run() { $this->ping(); }\n}\nfunction exercise() { helper(); }\n").unwrap();
            std::fs::write(root.join("deps.php"), "<?php\nfunction helper() {}\n").unwrap();
            std::fs::write(
                root.join("control.js"),
                "function jsTarget() {}\nfunction jsRun() { jsTarget(); }\n",
            )
            .unwrap();
            let db = dir.path().join("watch.lbug");
            let url = format!("file://{}", root.display());
            let repo = nestweaver_schema::repo_uid("test", &url);
            crate::index::index_directory(&root, &db, "test", &url, "initial").unwrap();
            let store = GraphStore::open_or_create(&db).unwrap();
            let watcher = CodeWatcher::new(&db, &root, "test");
            let caller = nestweaver_schema::symbol_uid(&repo, "models.php", "run", 7);
            let right = nestweaver_schema::symbol_uid(&repo, "models.php", "ping", 6);
            let assert_calls = || {
                let mut actual = std::collections::BTreeMap::new();
                for (source, target, kind, _, _) in store.load_typed_edges().unwrap() {
                    if source == caller && kind == "CALLS" {
                        *actual.entry(target).or_insert(0) += 1;
                    }
                }
                assert_eq!(
                    actual,
                    std::collections::BTreeMap::from([(right.clone(), 1)])
                );
                assert_matches_fresh(&store, &root, &url, "PHP peer method environment");
            };
            assert_calls();
            let other = root.join("other.php");
            for (label, content) in [
                ("add", Some("<?php\nfunction unrelated() {}\n")),
                ("edit", Some("<?php\nfunction editedUnrelated() {}\n")),
                ("remove", None),
            ] {
                if cold_cache {
                    let cache = crate::sidecar_path(&db, ".parsed_cache.bin");
                    let _ = std::fs::remove_file(&cache);
                    let _ = std::fs::remove_file(crate::parsed_cache::log_path(&cache));
                    crate::parsed_cache::forget_log_length(&cache);
                    let shared = shared_parsed_cache(&cache);
                    let mut parsed = shared.lock().unwrap();
                    parsed.refresh(&cache);
                    assert_eq!(parsed.len(), 0, "cold case must clear the shared cache");
                }
                match content {
                    Some(text) => std::fs::write(&other, text).unwrap(),
                    None => std::fs::remove_file(&other).unwrap(),
                }
                assert!(
                    matches!(
                        process_fixture_batch(
                            &watcher,
                            &store,
                            &repo,
                            &root,
                            std::slice::from_ref(&other)
                        ),
                        WatchBatchOutcome::Published { .. }
                    ),
                    "{label}"
                );
                assert_calls();
            }
            // This fixture calls the explicit-event publication primitive.
            // An admitted existing-file hint publishes even for identical
            // bytes; it must still preserve every exact edge and receiver.
            let before = edge_multiset(&store);
            let hinted =
                process_fixture_batch(&watcher, &store, &repo, &root, &[root.join("models.php")]);
            assert!(
                matches!(
                    hinted,
                    WatchBatchOutcome::Published {
                        files_processed: 1,
                        ..
                    }
                ),
                "explicit unchanged-file hint must publish one file: {hinted:?}"
            );
            assert_eq!(
                edge_multiset(&store),
                before,
                "hinted publication changed edges"
            );
            assert_calls();

            // Empty hints exercise this primitive's actual no-work branch.
            let before_empty = edge_multiset(&store);
            let generation = store.graph_generation();
            let empty = process_fixture_batch(&watcher, &store, &repo, &root, &[]);
            assert!(matches!(empty, WatchBatchOutcome::Unchanged), "{empty:?}");
            assert_eq!(store.graph_generation(), generation);
            assert_eq!(
                edge_multiset(&store),
                before_empty,
                "empty hint batch changed edges"
            );
            assert_calls();
        }
    }

    #[test]
    fn watcher_recreated_go_member_recovers_resolved_package_importers() {
        for cold_cache in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
            for subdir in ["a", "b", "factory", "app"] {
                std::fs::create_dir_all(root.join(subdir)).unwrap();
            }
            for (path, source) in [
                ("go.mod", "module example.test/watchedmembers\n\ngo 1.22\n"),
                ("a/types.go", "package alpha\ntype Client struct{}\n"),
                (
                    "a/caller.go",
                    "package alpha\nfunc Local(argument Client) { argument.Ping() }\n",
                ),
                (
                    "b/types.go",
                    "package beta\ntype Client struct{}\nfunc (receiver Client) Ping() string { return \"foreign\" }\n",
                ),
                (
                    "factory/factory.go",
                    "package factory\nimport choice \"example.test/watchedmembers/a\"\ntype Provider struct{}\nfunc (receiver Provider) Named() (values []*choice.Client) { return nil }\n",
                ),
                (
                    "app/app.go",
                    "package app\nimport left \"example.test/watchedmembers/a\"\nimport maker \"example.test/watchedmembers/factory\"\nfunc Direct(argument left.Client) { argument.Ping() }\nfunc Factory(provider maker.Provider) { for _, element := range provider.Named() { element.Ping() } }\n",
                ),
            ] {
                std::fs::write(root.join(path), source).unwrap();
            }
            let leaf = root.join("a/methods.go");
            let method =
                "package alpha\nfunc (receiver Client) Ping() string { return \"alpha\" }\n";
            std::fs::write(&leaf, method).unwrap();
            let db = dir.path().join("watch.lbug");
            let url = format!("file://{}", root.display());
            crate::index::index_directory(&root, &db, "test", &url, "initial").unwrap();
            let store = GraphStore::open_or_create(&db).unwrap();
            let uid = nestweaver_schema::repo_uid("test", &url);
            let watcher = CodeWatcher::new(&db, &root, "test");
            let publish = |paths: &[PathBuf]| {
                let outcome = watcher
                    .process_batch_with_io(
                        &store,
                        &uid,
                        &url,
                        paths,
                        &crate::index::FileSystemIndexEpilogueIo,
                    )
                    .unwrap();
                assert!(
                    matches!(outcome, WatchBatchOutcome::Published { .. }),
                    "cold={cold_cache}: {outcome:?}"
                );
            };
            let assert_calls = |target_path: Option<&str>| {
                let symbols = store.lookup_symbols_by_repo(&uid).unwrap();
                let target = target_path.map(|path| {
                    symbols
                        .iter()
                        .find(|s| s.name == "Ping" && s.file_path == path)
                        .unwrap()
                        .uid
                        .clone()
                });
                for name in ["Direct", "Factory", "Local"] {
                    let caller = symbols.iter().find(|s| s.name == name).unwrap();
                    let actual: HashSet<_> = store
                        .callees_of(&caller.uid)
                        .unwrap()
                        .into_iter()
                        .filter(|s| s.name == "Ping")
                        .map(|s| s.uid)
                        .collect();
                    assert_eq!(
                        actual,
                        target.iter().cloned().collect(),
                        "{name}, cold cache={cold_cache}"
                    );
                }
                target
            };
            let old_uid = assert_calls(Some("a/methods.go")).unwrap();
            std::fs::remove_file(&leaf).unwrap();
            publish(std::slice::from_ref(&leaf));
            assert_calls(None);
            if cold_cache {
                let cache = crate::sidecar_path(&db, ".parsed_cache.bin");
                let _ = std::fs::remove_file(&cache);
                let _ = std::fs::remove_file(crate::parsed_cache::log_path(&cache));
                crate::parsed_cache::forget_log_length(&cache);
                let shared = shared_parsed_cache(&cache);
                let mut parsed = shared.lock().unwrap();
                parsed.refresh(&cache);
                assert_eq!(parsed.len(), 0);
            }
            std::fs::write(&leaf, method.replacen("\n", "\n\n", 1)).unwrap();
            publish(std::slice::from_ref(&leaf));
            let new_uid = assert_calls(Some("a/methods.go")).unwrap();
            assert_ne!(old_uid, new_uid);
            let renamed = root.join("a/renamed.go");
            std::fs::rename(&leaf, &renamed).unwrap();
            publish(&[leaf, renamed]);
            assert_calls(Some("a/renamed.go"));
            // A provider moved out of the imported package is not a donor.
            let moved = root.join("b/moved.go");
            std::fs::rename(root.join("a/renamed.go"), &moved).unwrap();
            std::fs::write(&moved, method.replace("package alpha", "package beta")).unwrap();
            publish(&[root.join("a/renamed.go"), moved]);
            assert_calls(None);
        }
    }

    #[test]
    fn watcher_recreated_barrel_target_recovers_untouched_transitive_callers() {
        for cold_cache in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
            std::fs::create_dir_all(root.join("util")).unwrap();
            let leaf = root.join("util/strings.ts");
            let barrel = root.join("util/index.ts");
            let main = root.join("main.ts");
            std::fs::write(&leaf, "export function greet(): string { return 'hi'; }\n").unwrap();
            std::fs::write(&barrel, "export * from './strings';\n").unwrap();
            std::fs::write(&main, "import { greet } from './util';\nexport function hello(): string { return greet(); }\n").unwrap();
            let db = dir.path().join("watch.lbug");
            let store = GraphStore::open_or_create(&db).unwrap();
            let url = format!("file://{}", root.display());
            let uid = nestweaver_schema::repo_uid("test", &url);
            let watcher = CodeWatcher::new(&db, &root, "test");
            let publish = |paths: &[PathBuf], phase: &str| {
                let outcome = watcher
                    .process_batch_with_io(
                        &store,
                        &uid,
                        &url,
                        paths,
                        &crate::index::FileSystemIndexEpilogueIo,
                    )
                    .unwrap();
                assert!(
                    matches!(outcome, WatchBatchOutcome::Published { .. }),
                    "{phase}, cold cache={cold_cache}: {outcome:?}"
                );
            };
            let calls_greet = || {
                let hello = store.lookup_symbols_by_name("hello").unwrap();
                let greet = store.lookup_symbols_by_name("greet").unwrap();
                let (Some(hello), Some(greet)) = (hello.first(), greet.first()) else {
                    return false;
                };
                store
                    .load_typed_edges()
                    .unwrap()
                    .iter()
                    .any(|(source, target, kind, _, _)| {
                        source == &hello.uid && target == &greet.uid && kind == "CALLS"
                    })
            };
            publish(&[leaf.clone(), barrel, main], "initial snapshot");
            assert!(
                calls_greet(),
                "initial snapshot must establish hello -> greet"
            );
            std::fs::remove_file(&leaf).unwrap();
            publish(std::slice::from_ref(&leaf), "delete target");
            assert!(!calls_greet(), "delete must retract the former call target");
            if cold_cache {
                let cache = crate::sidecar_path(&db, ".parsed_cache.bin");
                let _ = std::fs::remove_file(&cache);
                let _ = std::fs::remove_file(crate::parsed_cache::log_path(&cache));
                // Model a cold cache after restart, including the writer's
                // process-local append-length evidence. Retaining that evidence
                // would correctly reject our deliberate manual log deletion.
                crate::parsed_cache::forget_log_length(&cache);
                let shared = shared_parsed_cache(&cache);
                let mut parsed = shared.lock().unwrap();
                parsed.refresh(&cache);
                assert_eq!(parsed.len(), 0, "cold-cache control must have no parses");
            }
            std::fs::write(
                &leaf,
                "export function greet(): string { return 'back'; }\n",
            )
            .unwrap();
            publish(&[leaf], "recreate target");
            let hello = store.lookup_symbols_by_name("hello").unwrap()[0]
                .uid
                .clone();
            let greet = store.lookup_symbols_by_name("greet").unwrap()[0]
                .uid
                .clone();
            let edges = store.load_typed_edges().unwrap();
            assert!(
                edges
                    .iter()
                    .any(|(source, target, kind, _, _)| source == &hello
                        && target == &greet
                        && kind == "CALLS"),
                "cold cache={cold_cache}: {edges:?}"
            );
        }
    }

    #[test]
    fn watch_first_records_generation_only_for_complete_initial_source_coverage() {
        for partial in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
            std::fs::create_dir_all(&root).unwrap();
            let first = root.join("first.js");
            let second = root.join("second.js");
            std::fs::write(&first, "export function first() {}\n").unwrap();
            std::fs::write(&second, "export function second() {}\n").unwrap();
            let db = dir.path().join("watch.lbug");
            let store = GraphStore::open_or_create(&db).unwrap();
            let url = format!("file://{}", root.display());
            let uid = nestweaver_schema::repo_uid("test", &url);
            let watcher = CodeWatcher::new(&db, &root, "test");
            let paths = if partial {
                vec![first.clone()]
            } else {
                vec![first.clone(), second]
            };
            let outcome = watcher
                .process_batch_with_io(
                    &store,
                    &uid,
                    &url,
                    &paths,
                    &crate::index::FileSystemIndexEpilogueIo,
                )
                .unwrap();
            assert!(
                matches!(outcome, WatchBatchOutcome::Published { .. }),
                "{outcome:?}"
            );
            assert_eq!(
                crate::resolver_generation::load(&db).generation_for(&uid),
                if partial {
                    0
                } else {
                    crate::resolver_generation::RESOLVER_GENERATION
                }
            );
            let old = crate::resolver_generation::ResolverGenerations {
                repos: std::collections::BTreeMap::from([(
                    uid.clone(),
                    crate::resolver_generation::RESOLVER_GENERATION - 1,
                )]),
            };
            std::fs::write(
                crate::sidecar_path(&db, crate::resolver_generation::RESOLVER_GENERATION_SIDECAR),
                serde_json::to_vec(&old).unwrap(),
            )
            .unwrap();
            std::fs::write(&first, "export function first() { return 2; }\n").unwrap();
            watcher
                .process_batch_with_io(
                    &store,
                    &uid,
                    &url,
                    &[first],
                    &crate::index::FileSystemIndexEpilogueIo,
                )
                .unwrap();
            assert_eq!(
                crate::resolver_generation::load(&db).generation_for(&uid),
                crate::resolver_generation::RESOLVER_GENERATION - 1,
                "ordinary edits must not claim a full generation upgrade"
            );
        }
    }

    #[test]
    fn spec_only_watcher_batch_refreshes_contract_source_and_notifies_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let old = root.join("openapi.yaml");
        let renamed = root.join("openapi.v2.yaml");
        std::fs::rename(&old, &renamed).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let notifications = AtomicUsize::new(0);

        let outcome = watcher
            .process_batch_and_notify(
                &store,
                &r_uid,
                &repo_url,
                &[old, renamed],
                &crate::index::FileSystemIndexEpilogueIo,
                Some(&|| {
                    notifications.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert!(matches!(
            outcome,
            WatchBatchOutcome::Published { files_processed: 0 }
        ));
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        let get = store
            .list_contracts(Some(&r_uid))
            .unwrap()
            .into_iter()
            .find(|contract| contract.uid.ends_with(":http:GET:/v1/items"))
            .unwrap();
        assert_eq!(get.source_path, "openapi.v2.yaml");
        assert!(
            store
                .list_implemented_contract_uids()
                .unwrap()
                .contains(&get.uid)
        );
    }

    #[test]
    fn controller_and_spec_batch_publish_matching_edges_and_symbol_metadata() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let spec = root.join("openapi.yaml");
        let controller = root.join("ItemsController.java");
        std::fs::write(
            &spec,
            "openapi: 3.0.0\ninfo: { title: t, version: \"1\" }\npaths:\n  /v1/items:\n    get:\n      responses: { \"200\": { description: ok } }\n    post:\n      responses: { \"200\": { description: ok } }\n",
        )
        .unwrap();
        std::fs::write(
            &controller,
            "@RestController\n@RequestMapping(\"/v1/items\")\npublic class ItemsController {\n  @GetMapping\n  public void list() {}\n  @PostMapping\n  public void create() {}\n}\n",
        )
        .unwrap();
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let notifications = AtomicUsize::new(0);

        let outcome = watcher
            .process_batch_and_notify(
                &store,
                &r_uid,
                &repo_url,
                &[spec, controller],
                &crate::index::FileSystemIndexEpilogueIo,
                Some(&|| {
                    notifications.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert!(matches!(
            outcome,
            WatchBatchOutcome::Published { files_processed: 1 }
        ));
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        let symbols = store.lookup_symbols_by_repo(&r_uid).unwrap();
        let create = symbols
            .iter()
            .find(|symbol| symbol.name == "create")
            .expect("modified controller method must publish");
        assert!(create.canonical_id.is_some());
        assert!(
            store.contracts_implemented_by(&create.uid).unwrap()[0]
                .0
                .ends_with(":http:POST:/v1/items")
        );
        let controller_class = symbols
            .iter()
            .find(|symbol| symbol.name == "ItemsController")
            .unwrap();
        assert_eq!(
            controller_class
                .framework_hint
                .as_ref()
                .map(|hint| hint.role.as_str()),
            Some("controller")
        );
    }

    #[test]
    fn malformed_spec_skips_before_publication_and_preserves_contracts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let spec = root.join("openapi.yaml");
        let before: Vec<_> = store
            .list_contracts(Some(&r_uid))
            .unwrap()
            .into_iter()
            .map(|contract| (contract.uid, contract.source_path))
            .collect();
        std::fs::write(&spec, "openapi: [unfinished").unwrap();
        let db_path = dir.path().join("watch.lbug");
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let notifications = AtomicUsize::new(0);

        let outcome = watcher
            .process_batch_and_notify(
                &store,
                &r_uid,
                &repo_url,
                &[spec],
                &crate::index::FileSystemIndexEpilogueIo,
                Some(&|| {
                    notifications.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        let after: Vec<_> = store
            .list_contracts(Some(&r_uid))
            .unwrap()
            .into_iter()
            .map(|contract| (contract.uid, contract.source_path))
            .collect();
        assert_eq!(after, before);
        assert!(!crate::sidecar_path(&db_path, ".index-dirty").exists());
    }

    #[test]
    fn final_snapshot_rejects_after_plan_spec_and_controller_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let db_path = dir.path().join("watch.lbug");
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let spec = root.join("openapi.yaml");
        let controller = root.join("ItemsController.java");
        let spec_get = std::fs::read_to_string(&spec).unwrap();
        let controller_get = std::fs::read_to_string(&controller).unwrap();
        let spec_post = "openapi: 3.0.0\ninfo: { title: t, version: \"1\" }\npaths:\n  /v1/items:\n    post:\n      responses: { \"200\": { description: ok } }\n";
        let controller_post = "@RestController\n@RequestMapping(\"/v1/items\")\npublic class ItemsController { @PostMapping public void create() {} }\n";

        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &r_uid,
                &repo_url,
                std::slice::from_ref(&spec),
                &crate::index::FileSystemIndexEpilogueIo,
                || std::fs::write(&spec, spec_post).unwrap(),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        std::fs::write(&spec, &spec_get).unwrap();

        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &r_uid,
                &repo_url,
                std::slice::from_ref(&spec),
                &crate::index::FileSystemIndexEpilogueIo,
                || std::fs::remove_file(&spec).unwrap(),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        std::fs::write(&spec, &spec_get).unwrap();

        let created_spec = root.join("openapi.v2.yaml");
        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &r_uid,
                &repo_url,
                std::slice::from_ref(&spec),
                &crate::index::FileSystemIndexEpilogueIo,
                || std::fs::write(&created_spec, spec_post).unwrap(),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        std::fs::remove_file(&created_spec).unwrap();

        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &r_uid,
                &repo_url,
                std::slice::from_ref(&controller),
                &crate::index::FileSystemIndexEpilogueIo,
                || std::fs::write(&controller, controller_post).unwrap(),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        std::fs::write(&controller, &controller_get).unwrap();

        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &r_uid,
                &repo_url,
                std::slice::from_ref(&controller),
                &crate::index::FileSystemIndexEpilogueIo,
                || std::fs::remove_file(&controller).unwrap(),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        std::fs::write(&controller, &controller_get).unwrap();

        let created_controller = root.join("NewController.java");
        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &r_uid,
                &repo_url,
                std::slice::from_ref(&controller),
                &crate::index::FileSystemIndexEpilogueIo,
                || std::fs::write(&created_controller, controller_post).unwrap(),
            )
            .unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        assert!(!crate::sidecar_path(&db_path, ".index-dirty").exists());
    }

    #[test]
    fn fresh_watcher_batch_builds_authoritative_source_and_contract_graph() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("fresh-repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        std::fs::write(
            repo_root.join("openapi.yaml"),
            "openapi: 3.0.0\ninfo: { title: t, version: \"1\" }\npaths:\n  /fresh:\n    get:\n      responses: { \"200\": { description: ok } }\n",
        )
        .unwrap();
        std::fs::write(
            repo_root.join("FreshController.java"),
            "@RestController\n@RequestMapping(\"/fresh\")\npublic class FreshController {\n  @GetMapping public void get() {}\n}\n",
        )
        .unwrap();
        let root = std::fs::canonicalize(repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let r_uid = nestweaver_schema::repo_uid("test", &repo_url);
        let store = GraphStore::in_memory().unwrap();
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let notifications = AtomicUsize::new(0);

        let outcome = watcher
            .process_batch_and_notify(
                &store,
                &r_uid,
                &repo_url,
                &[root.join("openapi.yaml"), root.join("FreshController.java")],
                &crate::index::FileSystemIndexEpilogueIo,
                Some(&|| {
                    notifications.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert!(matches!(
            outcome,
            WatchBatchOutcome::Published { files_processed: 1 }
        ));
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert!(store.lookup_repo(&r_uid).unwrap().is_some());
        let get_symbol = store
            .lookup_symbols_by_repo(&r_uid)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.name == "get")
            .expect("cold watcher must index unchanged controller source");
        assert!(
            store.contracts_implemented_by(&get_symbol.uid).unwrap()[0]
                .0
                .ends_with(":http:GET:/fresh")
        );
    }

    #[test]
    fn recovered_dirty_publication_is_refused_without_graph_success() {
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let db_path = dir.path().join("watch.lbug");
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let publication = watcher
            .establish_graph_publication_with_io(&store, &crate::index::FileSystemIndexEpilogueIo)
            .unwrap();
        drop(publication);
        let before = store.list_contracts(Some(&r_uid)).unwrap().len();

        let error = watcher
            .process_batch_with_io(
                &store,
                &r_uid,
                &repo_url,
                &[root.join("openapi.yaml")],
                &crate::index::FileSystemIndexEpilogueIo,
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("incomplete prior index publication")
        );
        assert!(crate::sidecar_path(&db_path, ".index-dirty").exists());
        assert_eq!(store.list_contracts(Some(&r_uid)).unwrap().len(), before);
    }

    #[test]
    fn supported_source_detection() {
        assert!(is_supported_source(Path::new("foo.js")));
        assert!(is_supported_source(Path::new("bar.ts")));
        assert!(is_supported_source(Path::new("baz.py")));
        assert!(is_supported_source(Path::new("qux.rs")));
        assert!(is_supported_source(Path::new("Main.java")));
        assert!(!is_supported_source(Path::new("readme.md")));
        assert!(!is_supported_source(Path::new("data.json")));
        assert!(!is_supported_source(Path::new("Makefile")));
    }

    #[test]
    fn minified_detection() {
        assert!(is_minified_or_bundled(Path::new("app.min.js")));
        assert!(is_minified_or_bundled(Path::new("vendor.bundle.js")));
        assert!(is_minified_or_bundled(Path::new("main.chunk.js")));
        assert!(!is_minified_or_bundled(Path::new("app.js")));
        assert!(!is_minified_or_bundled(Path::new("src/main.rs")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn one_code_edit_settles_after_one_hot_batch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let source_path = repo_root.join("service.js");
        std::fs::write(&source_path, "export function alpha() { return 1; }\n").unwrap();
        // Stage the replacement outside the watched tree so the only visible
        // source mutation is the atomic rename.
        let replacement = dir.path().join("replacement.js");
        std::fs::write(&replacement, "export function alpha() { return 2; }\n").unwrap();
        let root = std::fs::canonicalize(repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let db_path = dir.path().join("watch.lbug");
        crate::index::index_directory(&root, &db_path, "test", &repo_url, "sha-1").unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let notifications = Arc::new(AtomicUsize::new(0));
        let callback_count = notifications.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let watcher = CodeWatcher::new(&db_path, &root, "test")
            .with_debounce_ms(100)
            .with_ready_callback(move || {
                let _ = ready_tx.send(());
            });
        let stop = watcher.shutdown_handle();
        let handle = thread::spawn(move || {
            watcher.run_with_store(
                store,
                Some(Box::new(move || {
                    callback_count.fetch_add(1, Ordering::SeqCst);
                })),
            )
        });
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("code watcher should finish startup reconciliation");
        assert_eq!(
            notifications.load(Ordering::SeqCst),
            0,
            "startup must leave the already indexed fixture unchanged"
        );

        std::fs::rename(&replacement, &source_path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while notifications.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            notifications.load(Ordering::SeqCst),
            1,
            "the real edit must publish one code batch"
        );
        thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            notifications.load(Ordering::SeqCst),
            1,
            "parser reads must not feed another code watcher batch"
        );

        stop.stop();
        handle.join().unwrap().unwrap();
    }

    /// Regression (data loss on watch-first over a legacy DB): a repo whose
    /// full graph already lives under its `file://` identity must be ADOPTED by
    /// the watcher — not re-identified to an origin remote and pruned. Before
    /// this fix the watcher called `delete_repo_all_data(old_file_uid)` on
    /// startup and only inserted a minimal empty Repo node, silently emptying
    /// the graph until individual files happened to change.
    #[test]
    fn watcher_adopts_existing_file_identity_and_graph_survives() {
        use nestweaver_schema::{File, Symbol, SymbolKind, Visibility, repo_uid};

        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();

        // Give the working tree a git origin remote. Pre-fix this is exactly
        // what tripped the re-identify+prune path; post-fix the existing
        // file:// row must short-circuit BEFORE the origin is ever read.
        let _ = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo_root)
            .status();
        let _ = std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://example.com/acme/demo.git",
            ])
            .current_dir(&repo_root)
            .status();

        let instance = "test";
        let root_path = repo_root.display().to_string();
        let file_url = format!("file://{root_path}");
        let file_uid = repo_uid(instance, &file_url);
        let origin_uid = repo_uid(instance, "https://example.com/acme/demo.git");
        assert_ne!(file_uid, origin_uid);

        // Seed a full graph under the LEGACY file:// identity.
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: file_uid.clone(),
                url: file_url.clone(),
                indexed_sha: "sha-legacy".to_string(),
                staleness_commits_behind: 0,
                instance_id: instance.to_string(),
                name: None,
                root_path: Some(root_path.clone()),
            })
            .unwrap();
        let f_uid = nestweaver_schema::file_uid(&file_uid, "src/lib.rs");
        store
            .insert_file(&File {
                uid: f_uid.clone(),
                path: "src/lib.rs".to_string(),
                repo_uid: file_uid.clone(),
                content_hash: "hash".to_string(),
            })
            .unwrap();
        store.insert_repo_file_edge(&file_uid, &f_uid).unwrap();
        let s_uid = nestweaver_schema::symbol_uid(&file_uid, "src/lib.rs", "legacy_fn", 1);
        store
            .insert_symbol(&Symbol {
                uid: s_uid.clone(),
                name: "legacy_fn".to_string(),
                kind: SymbolKind::Function,
                repo_uid: file_uid.clone(),
                file_path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 3,
                signature: "fn legacy_fn()".to_string(),
                summary: None,
                content_hash: "h".to_string(),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: Visibility::Inferred,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            })
            .unwrap();
        store.insert_file_symbol_edge(&f_uid, &s_uid).unwrap();

        // Sanity: the symbol exists under the file:// uid before the watcher runs.
        let before = store.symbol_names_by_repo(&file_uid).unwrap();
        assert!(before.iter().any(|n| n == "legacy_fn"));

        // The watcher's identity decision must ADOPT the file:// identity.
        let (url, uid) = resolve_watch_identity(&store, instance, &repo_root).unwrap();
        assert_eq!(uid, file_uid, "watcher must adopt the existing file:// uid");
        assert_eq!(url, file_url);
        assert_ne!(
            uid, origin_uid,
            "watcher must NOT re-identify to the origin remote when a legacy graph exists"
        );

        // The existing graph SURVIVES — no prune happened.
        let after = store.symbol_names_by_repo(&file_uid).unwrap();
        assert!(
            after.iter().any(|n| n == "legacy_fn"),
            "the legacy graph must survive adoption, got {after:?}"
        );
        assert!(
            store.lookup_repo(&origin_uid).unwrap().is_none(),
            "no second (origin) Repo row must be minted"
        );
    }

    /// A genuinely fresh watch (no prior graph) with a `.git` origin mints the
    /// origin identity, as before — adoption only kicks in for existing rows.
    #[test]
    fn watcher_mints_origin_identity_on_fresh_watch() {
        use nestweaver_schema::repo_uid;

        let dir = tempfile::tempdir().unwrap();
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let _ = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo_root)
            .status();
        let added = std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://example.com/acme/fresh.git",
            ])
            .current_dir(&repo_root)
            .status();

        let store = GraphStore::in_memory().unwrap();
        let (url, uid) = resolve_watch_identity(&store, "test", &repo_root).unwrap();

        // Only assert the origin path when git actually configured the remote
        // (keeps the test hermetic if git is unavailable in the environment).
        if matches!(added, Ok(s) if s.success()) {
            assert_eq!(url, "https://example.com/acme/fresh.git");
            assert_eq!(uid, repo_uid("test", "https://example.com/acme/fresh.git"));
        }
    }

    /// Index the `index_fixture_repo` JS files (plus `extra`) into an ON-DISK
    /// graph, as `nestweaver index` would, so the filemeta cache and every
    /// sidecar exist. Returns the db path, canonical root and repo uid.
    fn index_fixture_repo_on_disk(
        dir: &tempfile::TempDir,
        extra: &[(&str, &str)],
    ) -> (PathBuf, PathBuf, String) {
        let repo_root = dir.path().join("repo");
        let files = [
            ("src/a.js", "export function helper() { return 7; }\n"),
            (
                "src/b.js",
                "import { helper } from './a.js';\nexport function alpha() { return helper() + 1; }\n",
            ),
            (
                "src/c.js",
                "import { alpha } from './b.js';\nexport function gamma() { return alpha() * 2; }\n",
            ),
        ];
        for (rel, body) in files.iter().chain(extra) {
            let path = repo_root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let root = std::fs::canonicalize(&repo_root).unwrap();
        let repo_url = format!("file://{}", root.display());
        let db_path = dir.path().join("graph.lbug");
        crate::index::index_directory(&root, &db_path, "test", &repo_url, "sha1").unwrap();
        (
            db_path,
            root,
            nestweaver_schema::repo_uid("test", &repo_url),
        )
    }

    #[test]
    fn cold_watcher_takes_one_real_mutation_lease_and_reaches_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.js"), "export function initial() {}\n").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let db = dir.path().join("graph.lbug");
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let gate = crate::write_gate::WriteGate::new();
        let batch_gate = gate.clone();
        let acquisitions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&acquisitions);
        let watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(Arc::new(
            move |label| {
                counted.fetch_add(1, Ordering::SeqCst);
                // Fails immediately on recursive acquisition, rather than
                // leaving the regression's watchdog thread deadlocked.
                let lease = batch_gate
                    .mutex()
                    .try_lock_owned()
                    .unwrap_or_else(|_| panic!("nested mutation lease: {label}"));
                Ok(Box::new(lease))
            },
        ));
        let stop = watcher.shutdown_handle();
        let watcher = watcher.with_ready_callback(move || stop.stop());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_store = Arc::clone(&store);
        let worker = std::thread::spawn(move || {
            done_tx
                .send(watcher.run_with_store(worker_store, None))
                .unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("cold watcher must reach readiness without nested writer admission")
            .unwrap();
        worker.join().unwrap();
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert!(gate.mutex().try_lock_owned().is_ok());
        assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
    }

    #[test]
    fn cold_empty_snapshot_accepts_its_own_publication_lease_but_rejects_an_intervening_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let db = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db).unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let watcher = CodeWatcher::new(&db, &root, "test");
        let raced = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                &url,
                &[],
                &crate::index::FileSystemIndexEpilogueIo,
                || {
                    drop(store.acquire_index_publication_lease().unwrap());
                },
            )
            .unwrap();
        assert!(
            matches!(raced, WatchBatchOutcome::Skipped { reason } if reason.to_string().contains("graph changed"))
        );
        assert!(store.lookup_repo(&uid).unwrap().is_none());
        let clean = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                &url,
                &[],
                &crate::index::FileSystemIndexEpilogueIo,
                || {},
            )
            .unwrap();
        assert!(
            matches!(clean, WatchBatchOutcome::Published { files_processed: 0 }),
            "{clean:?}"
        );
        assert!(store.lookup_repo(&uid).unwrap().is_some());
    }

    #[test]
    fn watcher_preparation_releases_writer_and_rejects_concurrent_graph_change() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let gate = crate::write_gate::WriteGate::new();
        let batch_gate = gate.clone();
        let mut watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(
            Arc::new(move |label| Ok(Box::new(batch_gate.blocking_lock(label)))),
        );
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let resume_rx = std::sync::Mutex::new(resume_rx);
        watcher.batch_plan_observer = Some(Arc::new(move || {
            ready_tx.send(()).unwrap();
            resume_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }));
        let changed = root.join("src/a.js");
        std::fs::write(&changed, "export function replacement() { return 9; }\n").unwrap();
        let worker_store = Arc::clone(&store);
        let worker_uid = uid.clone();
        let worker_root = root.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let outcome = process_fixture_batch(
                &watcher,
                &worker_store,
                &worker_uid,
                &worker_root,
                &[changed],
            );
            done_tx.send(outcome).unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let other_writer = gate
            .mutex()
            .try_lock_owned()
            .expect("complete parse/resolution preparation must not hold mutation ownership");
        store.update_repo_sha(&uid, "concurrent-writer").unwrap();
        store.bump_graph_generation();
        drop(other_writer);
        resume_tx.send(()).unwrap();
        let outcome = done_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            matches!(outcome, WatchBatchOutcome::Skipped { reason } if reason.to_string().contains("graph changed"))
        );
        worker.join().unwrap();
        assert!(repo_symbol_names(&store, &uid).contains("helper"));
        assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
        let retry = CodeWatcher::new(&db, &root, "test");
        assert!(matches!(
            process_fixture_batch(&retry, &store, &uid, &root, &[root.join("src/a.js")]),
            WatchBatchOutcome::Published { .. }
        ));
        let names = repo_symbol_names(&store, &uid);
        assert!(names.contains("replacement") && !names.contains("helper"));
        let fresh_db = dir.path().join("fresh.lbug");
        crate::index::index_directory(
            &root,
            &fresh_db,
            "test",
            &format!("file://{}", root.display()),
            "fresh",
        )
        .unwrap();
        let fresh = GraphStore::open_or_create(&fresh_db).unwrap();
        let edges = |db: &GraphStore| {
            let mut rows = db.load_typed_edges().unwrap();
            rows.sort_by_key(|row| format!("{row:?}"));
            rows
        };
        assert_eq!(
            edges(&store),
            edges(&fresh),
            "late admission/retry must retain full-index edge parity"
        );
    }

    #[test]
    fn watcher_admission_revalidates_edit_delete_parse_failure_and_recreation() {
        for (before, after) in [
            (
                Some("export function planned() {}\n"),
                Some("export function latest() {}\n"),
            ),
            (Some("export function planned() {}\n"), None),
            (
                Some("export function planned() {}\n"),
                Some("export function {{{"),
            ),
            (
                Some("export function {{{"),
                Some("export function latest() {}\n"),
            ),
            (None, Some("export function latest() {}\n")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
            let store = GraphStore::open_or_create(&db).unwrap();
            let changed = root.join("src/a.js");
            match before {
                Some(body) => std::fs::write(&changed, body).unwrap(),
                None => std::fs::remove_file(&changed).unwrap(),
            }
            let admission_path = changed.clone();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let admission_calls = Arc::clone(&calls);
            let watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(
                Arc::new(move |_| {
                    admission_calls.fetch_add(1, Ordering::SeqCst);
                    match after {
                        Some(body) => std::fs::write(&admission_path, body).unwrap(),
                        None => std::fs::remove_file(&admission_path).unwrap(),
                    }
                    Ok(Box::new(()))
                }),
            );
            let outcome = process_fixture_batch(&watcher, &store, &uid, &root, &[changed]);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(
                matches!(outcome, WatchBatchOutcome::Skipped { reason } if reason.to_string().contains("source or eligibility changed"))
            );
            assert!(repo_symbol_names(&store, &uid).contains("helper"));
            assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
        }
    }

    #[test]
    fn watcher_admission_revalidates_non_event_resolution_peers_and_new_inputs() {
        for create in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
            let store = GraphStore::open_or_create(&db).unwrap();
            let changed = root.join("src/a.js");
            std::fs::write(&changed, "export function replacement() {}\n").unwrap();
            let peer = root.join(if create {
                "src/brand_new.py"
            } else {
                "src/b.js"
            });
            let watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(
                Arc::new(move |_| {
                    std::fs::write(
                        &peer,
                        if create {
                            "def new_peer():\n    return 1\n"
                        } else {
                            "export function changedPeer() {}\n"
                        },
                    )
                    .unwrap();
                    Ok(Box::new(()))
                }),
            );
            let outcome = process_fixture_batch(&watcher, &store, &uid, &root, &[changed]);
            assert!(
                matches!(outcome, WatchBatchOutcome::Skipped { reason } if reason.to_string().contains("source or eligibility changed"))
            );
            assert!(repo_symbol_names(&store, &uid).contains("helper"));
            assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn watcher_admission_rejects_non_event_peer_readability_transitions() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        for initially_readable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (db, root, uid) = index_fixture_repo_on_disk(
                &dir,
                &[("tools/util.py", "def util():\n    return 1\n")],
            );
            let store = GraphStore::open_or_create(&db).unwrap();
            let generation = store.graph_generation();
            let changed = root.join("src/a.js");
            std::fs::write(&changed, "export function replacement() {}\n").unwrap();
            let peer = root.join("tools/util.py");
            if !initially_readable {
                std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            let admission_peer = peer.clone();
            let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&admissions);
            let watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(
                Arc::new(move |_| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    std::fs::set_permissions(
                        &admission_peer,
                        std::fs::Permissions::from_mode(if initially_readable {
                            0o000
                        } else {
                            0o644
                        }),
                    )
                    .unwrap();
                    Ok(Box::new(()))
                }),
            );
            let outcome = process_fixture_batch(&watcher, &store, &uid, &root, &[changed]);
            std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                admissions.load(Ordering::SeqCst),
                1,
                "preparation must reach late admission with a protected inaccessible peer"
            );
            assert!(
                matches!(outcome, WatchBatchOutcome::Skipped { reason } if reason.to_string().contains("source or eligibility changed"))
            );
            let names = repo_symbol_names(&store, &uid);
            assert!(
                names.contains("helper")
                    && names.contains("util")
                    && !names.contains("replacement")
            );
            assert_eq!(store.graph_generation(), generation);
            assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
        }
    }

    #[test]
    fn watcher_unrelated_runtime_output_does_not_invalidate_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[("runtime.log", "before\n")]);
        let store = GraphStore::open_or_create(&db).unwrap();
        let output = root.join("runtime.log");
        let watcher =
            CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(Arc::new(move |_| {
                std::fs::write(&output, "unrelated runtime output changed\n").unwrap();
                Ok(Box::new(()))
            }));
        let changed = root.join("src/a.js");
        std::fs::write(&changed, "export function replacement() { return 9; }\n").unwrap();
        let outcome = process_fixture_batch(&watcher, &store, &uid, &root, &[changed]);
        assert!(
            matches!(outcome, WatchBatchOutcome::Published { .. }),
            "{outcome:?}"
        );
        assert!(repo_symbol_names(&store, &uid).contains("replacement"));
    }

    #[test]
    fn cargo_manifest_only_edit_re_resolves_rust_library_calls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let manifest = root.join("Cargo.toml");
        let cargo =
            |name: &str| format!("[package]\nname='demo'\nversion='0.1.0'\n[lib]\nname='{name}'\n");
        std::fs::write(&manifest, cargo("actual_library")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn caller() { actual_library::alpha::helper(); }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub mod alpha;\n").unwrap();
        std::fs::write(root.join("src/alpha.rs"), "pub fn helper() {}\n").unwrap();
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &url, "sha").unwrap();
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let reader = watcher.reader_for(&url).unwrap();
        let snapshot = watcher.batch_input_snapshot(&reader, &[]).unwrap();
        assert!(
            snapshot
                .get(&manifest)
                .and_then(|value| readable_signature(value))
                .is_some()
        );
        let caller = nestweaver_schema::symbol_uid(&uid, "src/main.rs", "caller", 1);
        assert_eq!(
            store.callees_of(&caller).unwrap()[0].file_path,
            "src/alpha.rs"
        );
        std::fs::write(&manifest, cargo("different_library")).unwrap();
        assert!(matches!(
            process_fixture_batch(
                &watcher,
                &store,
                &uid,
                &root,
                std::slice::from_ref(&manifest)
            ),
            WatchBatchOutcome::Published { .. }
        ));
        assert!(store.callees_of(&caller).unwrap().is_empty());
        assert!(
            crate::manifest::manifest_debt_revision(&watcher.db_path)
                .unwrap()
                .is_some()
        );
        std::fs::write(&manifest, cargo("actual_library")).unwrap();
        assert!(matches!(
            process_fixture_batch(
                &watcher,
                &store,
                &uid,
                &root,
                std::slice::from_ref(&manifest)
            ),
            WatchBatchOutcome::Published { .. }
        ));
        assert_eq!(
            store.callees_of(&caller).unwrap()[0].file_path,
            "src/alpha.rs"
        );
        std::fs::remove_file(&manifest).unwrap();
        assert!(matches!(
            process_fixture_batch(
                &watcher,
                &store,
                &uid,
                &root,
                std::slice::from_ref(&manifest)
            ),
            WatchBatchOutcome::Published { .. }
        ));
        assert!(store.callees_of(&caller).unwrap().is_empty());

        std::fs::write(&manifest, cargo("actual_library")).unwrap();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &uid, &root, &[manifest]),
            WatchBatchOutcome::Published { .. }
        ));
        assert_eq!(
            store.callees_of(&caller).unwrap()[0].file_path,
            "src/alpha.rs"
        );
        let library = root.join("src/lib.rs");
        std::fs::remove_file(&library).unwrap();
        assert!(matches!(
            process_fixture_batch(
                &watcher,
                &store,
                &uid,
                &root,
                std::slice::from_ref(&library)
            ),
            WatchBatchOutcome::Published { .. }
        ));
        assert!(store.get_repo_resolver_inputs(&uid).unwrap().is_none());
        assert!(store.callees_of(&caller).unwrap().is_empty());
        std::fs::write(&library, "pub mod alpha;\n").unwrap();
        assert!(matches!(
            process_fixture_batch(&watcher, &store, &uid, &root, &[library]),
            WatchBatchOutcome::Published { .. }
        ));
        assert_eq!(
            store.callees_of(&caller).unwrap()[0].file_path,
            "src/alpha.rs"
        );
    }

    #[test]
    fn preparation_reader_binds_custom_tsconfig_extends_and_absent_workspace_probes() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, _) = index_fixture_repo_on_disk(
            &dir,
            &[
                (
                    "tsconfig.json",
                    "{\"extends\":\"./config/../config/custom.settings\"}",
                ),
                (
                    "config/custom.settings",
                    "{\"compilerOptions\":{\"paths\":{\"@owned/*\":[\"src/*\"]}}}",
                ),
            ],
        );
        let watcher = CodeWatcher::new(&db, &root, "test");
        let filesystem = watcher
            .reader_for(&format!("file://{}", root.display()))
            .unwrap();
        let initial = watcher.batch_input_snapshot(&filesystem, &[]).unwrap();
        assert_eq!(
            initial.get(&root.join("go.work")).map(String::as_str),
            Some("absent")
        );
        assert!(
            initial
                .get(&root.join("config/custom.settings"))
                .and_then(|value| readable_signature(value))
                .is_some()
        );
        let reader = PreparationReader {
            inner: &filesystem,
            signatures: &initial,
            invalidated: AtomicBool::new(false),
        };
        let discover = || {
            nestweaver_resolver::discover_workspace_context_with_files(
                &reader.list_files().unwrap(),
                |path| reader.read_file(path).map_err(std::io::Error::other),
            )
        };
        assert!(
            !discover().aliases.is_empty(),
            "valid custom extends must remain usable"
        );
        reader.ensure_valid().unwrap();
        let settings = root.join("config/custom.settings");
        let original = std::fs::read(&settings).unwrap();
        std::fs::write(
            &settings,
            "{\"compilerOptions\":{\"paths\":{\"@owned/*\":[\"other/*\"]}}}",
        )
        .unwrap();
        assert_ne!(
            watcher.batch_input_snapshot(&filesystem, &[]).unwrap(),
            initial
        );
        let _ = discover(); // Workspace discovery deliberately swallows failed reads.
        std::fs::write(&settings, original).unwrap();
        assert_eq!(
            watcher.batch_input_snapshot(&filesystem, &[]).unwrap(),
            initial
        );
        assert!(
            reader.ensure_valid().is_err(),
            "custom-extends A -> B -> A must poison the prepared plan"
        );
        std::fs::write(root.join("go.work"), "go 1.22\nuse ./module\n").unwrap();
        assert_ne!(
            watcher.batch_input_snapshot(&filesystem, &[]).unwrap(),
            initial,
            "creating a formerly absent workspace probe must invalidate final publication"
        );
    }

    #[test]
    fn preparation_reader_binds_explicit_workspace_config_outside_source_walk() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, _) = index_fixture_repo_on_disk(
            &dir,
            &[
                (
                    "tsconfig.json",
                    "{\"extends\":\"./node_modules/shared/custom.settings\"}",
                ),
                (
                    "node_modules/shared/custom.settings",
                    "{\"compilerOptions\":{\"paths\":{\"@owned/*\":[\"src/*\"]}}}",
                ),
            ],
        );
        let watcher = CodeWatcher::new(&db, &root, "test");
        let filesystem = watcher
            .reader_for(&format!("file://{}", root.display()))
            .unwrap();
        let initial = watcher.batch_input_snapshot(&filesystem, &[]).unwrap();
        let config = Path::new("node_modules/shared/custom.settings");
        assert!(!initial.files.contains(&config.to_path_buf()));
        assert!(
            initial
                .get(&root.join(config))
                .and_then(|value| readable_signature(value))
                .is_some()
        );
        let reader = PreparationReader {
            inner: &filesystem,
            signatures: &initial,
            invalidated: AtomicBool::new(false),
        };
        let context = nestweaver_resolver::discover_workspace_context_with_files(
            &reader.list_files().unwrap(),
            |path| reader.read_file(path).map_err(std::io::Error::other),
        );
        assert!(!context.aliases.is_empty());
        reader.ensure_valid().unwrap();
        let original = std::fs::read(root.join(config)).unwrap();
        std::fs::write(
            root.join(config),
            "{\"compilerOptions\":{\"paths\":{\"@owned/*\":[\"changed/*\"]}}}",
        )
        .unwrap();
        assert!(reader.read_file(config).is_err());
        std::fs::write(root.join(config), original).unwrap();
        assert_eq!(
            watcher.batch_input_snapshot(&filesystem, &[]).unwrap(),
            initial
        );
        assert!(reader.ensure_valid().is_err());
    }

    #[test]
    fn preparation_reader_latches_source_aba_and_swallowed_non_event_peer_reads() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, _) = index_fixture_repo_on_disk(&dir, &[]);
        let watcher = CodeWatcher::new(&db, &root, "test");
        let filesystem = watcher
            .reader_for(&format!("file://{}", root.display()))
            .unwrap();
        let initial = watcher.batch_input_snapshot(&filesystem, &[]).unwrap();
        let peer = Path::new("src/a.js");
        let original = std::fs::read(root.join(peer)).unwrap();
        let reader = PreparationReader {
            inner: &filesystem,
            signatures: &initial,
            invalidated: AtomicBool::new(false),
        };
        std::fs::write(
            root.join(peer),
            "export function helper() { return 'different type'; }\n",
        )
        .unwrap();
        // Helpers may intentionally swallow a peer read error and retain its
        // graph-only facts. The latch must still reject the aggregate plan.
        assert!(reader.read_file(peer).is_err());
        std::fs::write(root.join(peer), original).unwrap();
        assert_eq!(
            watcher.batch_input_snapshot(&filesystem, &[]).unwrap(),
            initial,
            "the final bytes alone cannot reveal this A -> B -> A read"
        );
        assert!(reader.ensure_valid().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preparation_reader_cannot_turn_inaccessible_aba_into_source_authority() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db, root, _) =
            index_fixture_repo_on_disk(&dir, &[("tools/util.py", "def util():\n    return 1\n")]);
        let watcher = CodeWatcher::new(&db, &root, "test");
        let filesystem = watcher
            .reader_for(&format!("file://{}", root.display()))
            .unwrap();
        let peer = root.join("tools/util.py");
        std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o000)).unwrap();
        let initial = watcher.batch_input_snapshot(&filesystem, &[]).unwrap();
        let reader = PreparationReader {
            inner: &filesystem,
            signatures: &initial,
            invalidated: AtomicBool::new(false),
        };
        std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&peer, "def unauthorized_new_fact():\n    return 2\n").unwrap();
        assert!(reader.read_file(Path::new("tools/util.py")).is_err());
        std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o000)).unwrap();
        let final_snapshot = watcher.batch_input_snapshot(&filesystem, &[]).unwrap();
        std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(initial, final_snapshot);
        assert!(
            reader.ensure_valid().is_err(),
            "stable inaccessible state may retain graph facts, never authorize newly read facts"
        );
    }

    #[test]
    fn watcher_rejects_requested_source_aba_before_mutation_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) =
            index_fixture_repo_on_disk(&dir, &[("tools/util.py", "def util():\n    return 1\n")]);
        let store = GraphStore::open_or_create(&db).unwrap();
        let path = root.join("tools/util.py");
        let original = std::fs::read(&path).unwrap();
        let restored = original.clone();
        let admission_path = path.clone();
        let watcher =
            CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(Arc::new(move |_| {
                std::fs::write(&admission_path, &restored).unwrap();
                Ok(Box::new(()))
            }));
        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                &format!("file://{}", root.display()),
                std::slice::from_ref(&path),
                &crate::index::FileSystemIndexEpilogueIo,
                || {
                    std::fs::write(&path, "def unauthorized_new_fact():\n    return 2\n").unwrap();
                },
            )
            .unwrap();
        std::fs::write(&path, original).unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        let names = repo_symbol_names(&store, &uid);
        assert!(names.contains("util") && !names.contains("unauthorized_new_fact"));
        assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
    }

    #[cfg(unix)]
    #[test]
    fn watcher_cannot_delete_an_initially_inaccessible_source_after_absence_aba() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) =
            index_fixture_repo_on_disk(&dir, &[("tools/util.py", "def util():\n    return 1\n")]);
        let store = GraphStore::open_or_create(&db).unwrap();
        let path = root.join("tools/util.py");
        let backup = root.join("tools/util.py.backup");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restored_path = path.clone();
        let restored_backup = backup.clone();
        let watcher =
            CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(Arc::new(move |_| {
                std::fs::rename(&restored_backup, &restored_path).unwrap();
                Ok(Box::new(()))
            }));
        let outcome = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                &format!("file://{}", root.display()),
                std::slice::from_ref(&path),
                &crate::index::FileSystemIndexEpilogueIo,
                || {
                    std::fs::rename(&path, &backup).unwrap();
                },
            )
            .unwrap();
        if backup.exists() {
            std::fs::rename(&backup, &path).unwrap();
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
        assert!(repo_symbol_names(&store, &uid).contains("util"));
        assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
    }

    #[test]
    fn preparation_reader_preserves_canonical_non_utf8_and_cr_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("legacy.js"),
            b"// latin \xe9\rexport function legacy() {}\r",
        )
        .unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("graph.lbug"), &root, "test");
        let filesystem = watcher
            .reader_for(&format!("file://{}", root.display()))
            .unwrap();
        let initial = watcher.batch_input_snapshot(&filesystem, &[]).unwrap();
        let reader = PreparationReader {
            inner: &filesystem,
            signatures: &initial,
            invalidated: AtomicBool::new(false),
        };
        assert_eq!(
            reader.read_file(Path::new("legacy.js")).unwrap(),
            filesystem.read_file(Path::new("legacy.js")).unwrap()
        );
        reader.ensure_valid().unwrap();
    }

    #[test]
    fn watcher_cancellation_at_admission_leaves_no_dirty_authority() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = GraphStore::open_or_create(&db).unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let shutdown = watcher.shutdown_handle();
        let watcher = watcher.with_mutation_lease_factory(Arc::new(move |_| {
            shutdown.stop();
            Ok(Box::new(()))
        }));
        let changed = root.join("src/a.js");
        std::fs::write(&changed, "export function replacement() {}\n").unwrap();
        assert!(
            matches!(process_fixture_batch(&watcher, &store, &uid, &root, &[changed]), WatchBatchOutcome::Skipped { reason } if reason.is::<WatchBatchStopped>())
        );
        assert!(repo_symbol_names(&store, &uid).contains("helper"));
        assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
    }

    #[test]
    fn watcher_busy_publication_returns_without_holding_writer_or_dropping_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let gate = crate::write_gate::WriteGate::new();
        let worker_gate = gate.clone();
        let watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(Arc::new(
            move |label| Ok(Box::new(worker_gate.blocking_lock(label))),
        ));
        let changed = root.join("src/a.js");
        std::fs::write(&changed, "export function replacement() {}\n").unwrap();
        let publication = store.acquire_index_publication_lease().unwrap();
        let worker_store = Arc::clone(&store);
        let worker_uid = uid.clone();
        let worker_root = root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(process_fixture_batch(
                &watcher,
                &worker_store,
                &worker_uid,
                &worker_root,
                &[changed],
            ))
            .unwrap();
        });
        let outcome = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("watcher must not wait on publication while owning the writer gate");
        assert!(
            matches!(outcome, WatchBatchOutcome::Skipped { reason } if reason.to_string().contains("publication busy"))
        );
        worker.join().unwrap();
        let writer = gate.mutex().try_lock_owned().unwrap();
        drop(writer);
        drop(publication);
        assert!(!crate::sidecar_path(&db, ".index-dirty").exists());
        let retry = CodeWatcher::new(&db, &root, "test");
        assert!(matches!(
            process_fixture_batch(&retry, &store, &uid, &root, &[root.join("src/a.js")]),
            WatchBatchOutcome::Published { .. }
        ));
    }

    /// A watcher batch adds its fresh parses to the parse cache, so the
    /// whole-graph pass after it re-reads no file.
    #[cfg(unix)]
    #[test]
    fn a_watcher_batch_caches_its_parses() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        std::fs::create_dir_all(alpha.join("src")).unwrap();
        std::fs::create_dir_all(beta.join("src")).unwrap();
        std::fs::write(
            alpha.join("src/a.js"),
            "export function alphaFn() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(
            beta.join("src/b.js"),
            "export function betaFn() { return alphaFn(); }\n",
        )
        .unwrap();
        let alpha = std::fs::canonicalize(&alpha).unwrap();
        let beta = std::fs::canonicalize(&beta).unwrap();
        let db_path = dir.path().join("graph.lbug");
        for root in [&alpha, &beta] {
            crate::index::index_directory(
                root,
                &db_path,
                "test",
                &format!("file://{}", root.display()),
                "sha",
            )
            .unwrap();
        }
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let watcher = CodeWatcher::new(&db_path, &alpha, "test")
            .with_debounce_ms(100)
            .with_ready_callback(move || {
                let _ = ready_tx.send(());
            });
        let stop = watcher.shutdown_handle();
        let run_store = Arc::clone(&store);
        let handle = std::thread::spawn(move || watcher.run_with_store(run_store, None));
        ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        std::fs::write(
            alpha.join("src/a.js"),
            "export function alphaFn() { return 2; }\n",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !crate::cross_repo_links::cross_repo_links_pending(&db_path)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(crate::cross_repo_links::cross_repo_links_pending(&db_path));
        stop.stop();
        handle.join().unwrap().unwrap();
        let report = crate::cross_repo_links::reconcile_cross_repo_links(
            &store,
            &db_path,
            crate::index_limits::IndexLimits::default(),
            None,
            &|| false,
        )
        .unwrap();
        assert_eq!(report.reparsed, 0, "{report:?}");
    }

    /// A direct watch (no daemon) pays the cross-repo link debt its own
    /// batches record: an edit in alpha drops beta's links into it, and the
    /// watcher's relinker restores them after its quiet period and clears
    /// the debt. The relinker stops with the watcher.
    #[cfg(unix)]
    #[test]
    fn a_direct_watch_restores_cross_repo_links_after_the_debounce() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        std::fs::create_dir_all(alpha.join("src")).unwrap();
        std::fs::create_dir_all(beta.join("src")).unwrap();
        std::fs::write(alpha.join("package.json"), "{\"name\":\"@org/alpha\"}\n").unwrap();
        std::fs::write(beta.join("package.json"), "{\"name\":\"@org/beta\"}\n").unwrap();
        let helper = "const { betaUtil } = require('@org/beta');\nexport function alphaHelper() { return 1; }\nexport function alphaUses() {\n  return betaUtil();\n}\n";
        std::fs::write(alpha.join("src/helper.js"), helper).unwrap();
        std::fs::write(
            beta.join("src/caller.js"),
            "const { alphaHelper } = require('@org/alpha');\nexport function betaCaller() {\n  return alphaHelper();\n}\nexport function betaUtil() { return 2; }\n",
        )
        .unwrap();
        let alpha = std::fs::canonicalize(&alpha).unwrap();
        let beta = std::fs::canonicalize(&beta).unwrap();
        let db_path = dir.path().join("graph.lbug");
        for root in [&alpha, &beta] {
            crate::index::index_directory(
                root,
                &db_path,
                "test",
                &format!("file://{}", root.display()),
                "sha",
            )
            .unwrap();
        }
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        crate::cross_repo_links::mark_cross_repo_links_pending(&db_path, "fixture");
        crate::cross_repo_links::reconcile_cross_repo_links(
            &store,
            &db_path,
            crate::index_limits::IndexLimits::default(),
            None,
            &|| false,
        )
        .unwrap();
        let links = || {
            let mut links: Vec<_> = store
                .list_inferred_cross_repo_links()
                .unwrap()
                .into_iter()
                .map(|(s, t, c, l, e)| (s, t, c.to_bits(), l, e))
                .collect();
            links.sort();
            links
        };
        let before = links();
        assert_eq!(before.len(), 2);
        let owed = || crate::cross_repo_links::cross_repo_links_pending(&db_path);
        assert!(!owed());

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let watcher = CodeWatcher::new(&db_path, &alpha, "test")
            .with_debounce_ms(100)
            .with_cross_repo_relinker(crate::cross_repo_links::CrossRepoRelinkTiming {
                tick: Duration::from_millis(20),
                debounce: Duration::from_millis(1500),
                ..Default::default()
            })
            .with_ready_callback(move || {
                let _ = ready_tx.send(());
            });
        let stop = watcher.shutdown_handle();
        let run_store = Arc::clone(&store);
        let handle = std::thread::spawn(move || watcher.run_with_store(run_store, None));
        ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();

        std::fs::write(alpha.join("src/helper.js"), format!("{helper}// edited\n")).unwrap();
        let wait = |done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            done()
        };
        assert!(
            wait(&|| owed() && links().is_empty()),
            "the batch drops the links and records the debt"
        );
        assert!(
            wait(&|| !owed() && links() == before),
            "the relinker restores the links and clears the debt"
        );

        stop.stop();
        handle.join().unwrap().unwrap();
        // The batch's parse went to the cache: nothing left to re-read.
        let report = crate::cross_repo_links::reconcile_cross_repo_links(
            &store,
            &db_path,
            crate::index_limits::IndexLimits::default(),
            None,
            &|| false,
        )
        .unwrap();
        assert_eq!(report.reparsed, 0, "{report:?}");
    }

    /// Start a code watcher over `root`, stop it at readiness, and return how
    /// many batch leases (`watch_code_batch`) its startup took — zero means
    /// startup ran no batch at all.
    fn code_startup_batches(db_path: &Path, root: &Path, store: &Arc<GraphStore>) -> u32 {
        use std::sync::atomic::AtomicU32;
        let batches = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&batches);
        let factory: WatchMutationLeaseFactory = Arc::new(move |label: &'static str| {
            if label == "watch_code_batch" {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Box::new(()) as Box<dyn WatchMutationLease>)
        });
        let watcher = CodeWatcher::new(db_path, root, "test").with_mutation_lease_factory(factory);
        let stop = watcher.shutdown_handle();
        watcher
            .with_ready_callback(move || stop.stop())
            .run_with_store(store.clone(), None)
            .unwrap();
        batches.load(Ordering::SeqCst)
    }

    #[test]
    fn code_startup_reconciles_spec_only_downtime_and_settles_once() {
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir().unwrap();
        let (store, r_uid, repo_url, root) = index_contract_fixture(&dir);
        let db = dir.path().join("watch.lbug");
        let old = root.join("openapi.yaml");
        let renamed = root.join("openapi.v2.yaml");
        std::fs::rename(&old, &renamed).unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let notifications = AtomicUsize::new(0);
        assert!(
            watcher
                .attempt_reconciliation(
                    &store,
                    &r_uid,
                    &repo_url,
                    Some(&|| {
                        notifications.fetch_add(1, Ordering::SeqCst);
                    }),
                    0
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .any(|contract| contract.source_path == "openapi.v2.yaml")
        );
        let generation = store.graph_generation();
        assert!(
            watcher
                .attempt_reconciliation(&store, &r_uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.graph_generation(),
            generation,
            "unchanged restart must not republish"
        );
        let valid = std::fs::read_to_string(&renamed).unwrap();
        std::fs::write(&renamed, valid.replace("    get:", "    post:")).unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &r_uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .any(|contract| contract.source_path == "openapi.v2.yaml"
                    && contract.verb.as_deref() == Some("POST"))
        );
        let added = root.join("added.graphql");
        std::fs::write(&added, "type Query { fixture: String }\n").unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &r_uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .any(|contract| contract.source_path == "added.graphql")
        );
        std::fs::remove_file(&added).unwrap();
        std::fs::remove_file(&renamed).unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &r_uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .all(|contract| !matches!(
                    contract.source_path.as_str(),
                    "added.graphql" | "openapi.v2.yaml"
                ))
        );
        std::fs::write(&renamed, valid).unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &r_uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        let generation = store.graph_generation();
        std::fs::write(&renamed, "openapi: [unfinished").unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &r_uid, &repo_url, None, 0)
                .unwrap()
                .is_some()
        );
        assert_eq!(store.graph_generation(), generation);
        assert!(
            store
                .list_contracts(Some(&r_uid))
                .unwrap()
                .iter()
                .any(|contract| contract.source_path == "openapi.v2.yaml")
        );
        assert!(
            !code_debt(&db).is_empty(),
            "malformed spec must retain durable debt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn code_startup_unreadable_spec_preserves_contracts_and_discloses_debt() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (store, uid, url, root) = index_contract_fixture(&dir);
        let db = dir.path().join("watch.lbug");
        let spec = root.join("openapi.yaml");
        let before = serde_json::to_value(store.list_contracts(Some(&uid)).unwrap()).unwrap();
        std::fs::set_permissions(&spec, std::fs::Permissions::from_mode(0o000)).unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let generation = store.graph_generation();
        let result = watcher.attempt_reconciliation(&store, &uid, &url, None, 0);
        std::fs::set_permissions(&spec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(result.unwrap().is_some());
        assert_eq!(store.graph_generation(), generation);
        assert_eq!(
            serde_json::to_value(store.list_contracts(Some(&uid)).unwrap()).unwrap(),
            before
        );
        assert!(!code_debt(&db).is_empty());
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &url, None, 0)
                .unwrap()
                .is_none()
        );
        assert!(code_debt(&db).is_empty());
    }

    #[test]
    fn code_startup_detects_manifest_only_downtime_and_does_not_repeat_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(
            &dir,
            &[(
                "package.json",
                "{\"name\":\"fixture\",\"main\":\"src/a.js\"}",
            )],
        );
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        std::fs::write(
            root.join("package.json"),
            "{\"name\":\"fixture\",\"main\":\"src/b.js\"}",
        )
        .unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let generation = store.graph_generation();
        assert!(
            watcher
                .attempt_reconciliation(
                    &store,
                    &uid,
                    &format!("file://{}", root.display()),
                    None,
                    0
                )
                .unwrap()
                .is_none()
        );
        assert!(
            store.graph_generation() > generation,
            "manifest-only downtime must invalidate stale metadata"
        );
        let generation = store.graph_generation();
        assert!(
            watcher
                .attempt_reconciliation(
                    &store,
                    &uid,
                    &format!("file://{}", root.display()),
                    None,
                    0
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.graph_generation(),
            generation,
            "unchanged manifest must not publish again on every restart"
        );
        let nested = root.join("packages/fixture/package.json");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::rename(root.join("package.json"), &nested).unwrap();
        for recreate in [false, true] {
            if recreate {
                std::fs::write(root.join("package.json"), "{\"name\":\"again\"}").unwrap();
            }
            let generation = store.graph_generation();
            assert!(
                watcher
                    .attempt_reconciliation(
                        &store,
                        &uid,
                        &format!("file://{}", root.display()),
                        None,
                        0
                    )
                    .unwrap()
                    .is_none()
            );
            assert!(store.graph_generation() > generation);
            let generation = store.graph_generation();
            assert!(
                watcher
                    .attempt_reconciliation(
                        &store,
                        &uid,
                        &format!("file://{}", root.display()),
                        None,
                        0
                    )
                    .unwrap()
                    .is_none()
            );
            assert_eq!(store.graph_generation(), generation);
            if !recreate {
                std::fs::remove_file(&nested).unwrap();
                assert!(
                    watcher
                        .attempt_reconciliation(
                            &store,
                            &uid,
                            &format!("file://{}", root.display()),
                            None,
                            0
                        )
                        .unwrap()
                        .is_none()
                );
                assert!(
                    !crate::manifest::working_tree_manifest_requires_reconciliation(
                        &store,
                        &db,
                        &uid,
                        &watcher
                            .reader_for(&format!("file://{}", root.display()))
                            .unwrap()
                    )
                    .unwrap()
                );
            }
        }
    }

    #[test]
    fn code_startup_invalid_manifest_predecessor_retains_debt_without_generation_churn() {
        for corrupt in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (db, root, uid) =
                index_fixture_repo_on_disk(&dir, &[("package.json", "{\"name\":\"fixture\"}")]);
            let cache = crate::manifest::manifest_cache_path(&db);
            if corrupt {
                std::fs::write(&cache, "invalid predecessor").unwrap();
            } else {
                std::fs::remove_file(&cache).unwrap();
            }
            std::fs::write(root.join("package.json"), "{\"name\":\"changed\"}").unwrap();
            let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
            let watcher = CodeWatcher::new(&db, &root, "test");
            let generation = store.graph_generation();
            assert!(
                watcher
                    .attempt_reconciliation(
                        &store,
                        &uid,
                        &format!("file://{}", root.display()),
                        None,
                        0
                    )
                    .unwrap()
                    .is_none()
            );
            assert!(store.graph_generation() > generation);
            assert!(
                crate::manifest::manifest_debt_revision(&db)
                    .unwrap()
                    .is_some()
            );
            assert!(crate::manifest::current_manifest_snapshot(&store, &db).is_err());
            let generation = store.graph_generation();
            assert!(
                watcher
                    .attempt_reconciliation(
                        &store,
                        &uid,
                        &format!("file://{}", root.display()),
                        None,
                        0
                    )
                    .unwrap()
                    .is_none()
            );
            assert_eq!(store.graph_generation(), generation);
            assert!(
                crate::manifest::manifest_debt_revision(&db)
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    fn d_quality_contract_debt_after_cancel_and_source_revert() {
        let dir = tempfile::tempdir().unwrap();
        let controller_get = "@RestController\n@RequestMapping(\"/items\")\npublic class ItemsController {\n @GetMapping public void list() {}\n}\n";
        let controller_post = "@RestController\n@RequestMapping(\"/items\")\npublic class ItemsController {\n @PostMapping public void create() {}\n}\n";
        let mut extra = vec![
            ("ItemsController.java".to_owned(), controller_get.to_owned()),
            ("openapi.yaml".to_owned(), "openapi: 3.0.0\ninfo: { title: t, version: \"1\" }\npaths:\n  /items:\n    get:\n      responses: { \"200\": { description: ok } }\n    post:\n      responses: { \"200\": { description: ok } }\n".to_owned()),
        ];
        for i in 0..130 {
            extra.push((
                format!("z{i:03}.js"),
                format!("export function filler{i}() {{ return 1; }}\n"),
            ));
        }
        let borrowed: Vec<_> = extra
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &borrowed);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let repo_url = format!("file://{}", root.display());
        let baseline = CodeWatcher::new(&db, &root, "test");
        assert!(
            baseline
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        let settled = baseline.startup_drift(&store, &uid, &repo_url).unwrap();
        assert!(
            settled.replay.is_empty() && !settled.spec_changed,
            "prime successful spec evidence before exercising cancellation"
        );
        std::fs::write(root.join("ItemsController.java"), controller_post).unwrap();
        for i in 0..130 {
            std::fs::write(
                root.join(format!("z{i:03}.js")),
                format!("export function filler{i}() {{ return 2; }}\n"),
            )
            .unwrap();
        }
        let watcher = CodeWatcher::new(&db, &root, "test");
        let stop = watcher.shutdown_handle();
        struct StopOnDrop(ShutdownHandle);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let watcher = watcher.with_mutation_lease_factory(Arc::new(move |_| {
            Ok(Box::new(StopOnDrop(stop.clone())) as Box<dyn WatchMutationLease>)
        }));
        assert!(
            watcher
                .attempt_reconciliation(
                    &store,
                    &uid,
                    &format!("file://{}", root.display()),
                    None,
                    0
                )
                .is_err()
        );
        let create_uid = uid_of(&store, &uid, "create");
        assert!(
            store
                .contracts_implemented_by(&create_uid)
                .unwrap()
                .is_empty(),
            "first chunk intentionally defers contract publication"
        );
        assert_eq!(
            store.contract_derivation_failures(Some(&uid)).unwrap(),
            vec![uid.clone()]
        );
        // Only the three unprocessed sorted paths revert; the controller and
        // first 127 filler edits are already committed and remain on disk.
        for i in 127..130 {
            std::fs::write(
                root.join(format!("z{i:03}.js")),
                format!("export function filler{i}() {{ return 1; }}\n"),
            )
            .unwrap();
        }
        let watcher = CodeWatcher::new(&db, &root, "test");
        let repo_url = format!("file://{}", root.display());
        let drift = watcher.startup_drift(&store, &uid, &repo_url).unwrap();
        assert!(!drift.spec_changed);
        for (path, hash) in store.list_file_hashes_by_repo(&uid).unwrap() {
            assert_eq!(
                crate::hash::blake3_hex(&std::fs::read_to_string(root.join(&path)).unwrap()),
                hash,
                "no source content drift remains to trigger recovery: {path}"
            );
        }
        assert!(
            !drift.replay.is_empty(),
            "durable resolution debt survives cancellation even with current content hashes"
        );
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        let implemented = store.contracts_implemented_by(&create_uid).unwrap();
        assert!(
            implemented
                .iter()
                .any(|(contract, _)| contract.ends_with(":http:POST:/items")),
            "scoped contract debt must repair the committed controller: {implemented:?}"
        );
        assert!(
            store
                .contract_derivation_failures(Some(&uid))
                .unwrap()
                .is_empty()
        );
        let generation = store.graph_generation();
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.graph_generation(), generation);
    }

    #[test]
    fn d_quality_evidence_failure_retains_note_and_cross_repo_repair_debts() {
        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha");
        let beta = dir.path().join("beta");
        let vault = dir.path().join("vault");
        for root in [&alpha, &beta, &vault] {
            std::fs::create_dir_all(root).unwrap();
        }
        let alpha = std::fs::canonicalize(alpha).unwrap();
        let beta = std::fs::canonicalize(beta).unwrap();
        std::fs::write(alpha.join("package.json"), "{\"name\":\"@org/alpha\"}").unwrap();
        std::fs::write(beta.join("package.json"), "{\"name\":\"@org/beta\"}").unwrap();
        let helper = alpha.join("helper.js");
        std::fs::write(&helper, "export function alphaHelper() { return 1; }\n").unwrap();
        std::fs::write(beta.join("caller.js"), "const { alphaHelper } = require('@org/alpha');\nexport function betaCaller() {\n return alphaHelper();\n}\n").unwrap();
        std::fs::write(
            vault.join("helper.md"),
            "# Helper\n\nThe alphaHelper function returns a value.\n",
        )
        .unwrap();
        let db = dir.path().join("graph.lbug");
        crate::index_md::index_markdown_directory(&vault, &db, "test", "vault").unwrap();
        for root in [&alpha, &beta] {
            crate::index::index_directory(
                root,
                &db,
                "test",
                &format!("file://{}", root.display()),
                "sha",
            )
            .unwrap();
        }
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        crate::code_links::reconcile_code_links(
            &store,
            &crate::config::CrossDomainConfig::default(),
        )
        .unwrap();
        crate::cross_repo_links::mark_cross_repo_links_pending(&db, "fixture");
        crate::cross_repo_links::reconcile_cross_repo_links(
            &store,
            &db,
            crate::index_limits::IndexLimits::default(),
            None,
            &|| false,
        )
        .unwrap();
        let repo_url = format!("file://{}", alpha.display());
        let uid = nestweaver_schema::repo_uid("test", &repo_url);
        let target = uid_of(&store, &uid, "alphaHelper");
        let note_links = || {
            store
                .list_references_code_edges()
                .unwrap()
                .into_iter()
                .filter(|(_, to, _, _)| to == &target)
                .count()
        };
        let cross_links = || {
            store
                .list_inferred_cross_repo_links()
                .unwrap()
                .into_iter()
                .filter(|(_, to, _, _, _)| to == &target)
                .count()
        };
        assert!(
            note_links() > 0 && cross_links() > 0,
            "actual incumbent links are required"
        );
        assert!(!crate::code_links::code_links_pending(&db));
        assert!(!crate::cross_repo_links::cross_repo_links_pending(&db));
        let evidence = crate::sidecar_path(&db, ".filemeta.json");
        let original = std::fs::read(&evidence).unwrap();
        std::fs::write(&helper, "export function alphaHelper() { return 9; }\n").unwrap();
        let watcher = CodeWatcher::new(&db, &alpha, "test");
        let failure = watcher
            .process_batch_with_io_and_hook(
                &store,
                &uid,
                &repo_url,
                &[helper],
                &crate::index::FileSystemIndexEpilogueIo,
                || {
                    std::fs::remove_file(&evidence).unwrap();
                    std::fs::create_dir(&evidence).unwrap();
                },
            )
            .expect("committed evidence failure must preserve the live watcher");
        let WatchBatchOutcome::PublishedPending {
            reason: failure, ..
        } = failure
        else {
            panic!("obstructed postcommit evidence must remain explicitly owed");
        };
        assert!(
            failure.to_string().contains("filemeta") || failure.to_string().contains("directory"),
            "{failure:#}"
        );
        assert!(
            !store.is_index_publication_dirty(),
            "source commit finalized before evidence failure"
        );
        assert_eq!(note_links(), 0);
        assert_eq!(cross_links(), 0);
        assert!(
            crate::code_links::code_links_pending(&db),
            "committed source replacement owes note repairs despite evidence failure"
        );
        assert!(
            crate::cross_repo_links::cross_repo_links_pending(&db),
            "committed source replacement owes cross-repo repairs despite evidence failure"
        );
        std::fs::remove_dir(&evidence).unwrap();
        std::fs::write(&evidence, original).unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        assert!(
            crate::code_links::code_links_pending(&db)
                && crate::cross_repo_links::cross_repo_links_pending(&db)
        );
        crate::code_links::reconcile_code_links(
            &store,
            &crate::config::CrossDomainConfig::default(),
        )
        .unwrap();
        crate::cross_repo_links::reconcile_cross_repo_links(
            &store,
            &db,
            crate::index_limits::IndexLimits::default(),
            None,
            &|| false,
        )
        .unwrap();
        assert!(
            note_links() > 0 && cross_links() > 0,
            "both actual link populations must heal"
        );
    }

    #[test]
    fn code_startup_releases_lease_and_checks_stop_between_bounded_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        for i in 0..260 {
            std::fs::write(
                root.join(format!("src/new_{i}.js")),
                format!("export function new_{i}() {{ return {i}; }}\n"),
            )
            .unwrap();
        }
        let watcher = CodeWatcher::new(&db, &root, "test");
        let stop = watcher.shutdown_handle();
        struct StopOnDrop(ShutdownHandle);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let factory: WatchMutationLeaseFactory =
            Arc::new(
                move |_| Ok(Box::new(StopOnDrop(stop.clone())) as Box<dyn WatchMutationLease>),
            );
        let watcher = watcher.with_mutation_lease_factory(factory);
        let result = watcher.attempt_reconciliation(
            &store,
            &uid,
            &format!("file://{}", root.display()),
            None,
            0,
        );
        assert!(
            result.is_err(),
            "shutdown between chunks must refuse remaining replay"
        );
        let names = repo_symbol_names(&store, &uid);
        let replayed = names.iter().filter(|name| name.starts_with("new_")).count();
        assert!(
            replayed > 0 && replayed <= 128,
            "one bounded lease may ingest at most 128 paths before stop: {replayed}"
        );
    }

    #[test]
    fn startup_oversized_spec_does_not_block_unrelated_source_convergence() {
        for previously_indexed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let spec = "openapi: 3.0.0\ninfo: { title: t, version: '1' }\npaths:\n  /old:\n    get:\n      responses: { '200': { description: ok } }\n";
            let extras: Vec<(&str, &str)> = if previously_indexed {
                vec![("openapi.yaml", spec)]
            } else {
                Vec::new()
            };
            let (db, root, uid) = index_fixture_repo_on_disk(&dir, &extras);
            let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
            assert_eq!(
                store
                    .list_contracts(Some(&uid))
                    .unwrap()
                    .iter()
                    .filter(|contract| contract.source_path == "openapi.yaml")
                    .count(),
                usize::from(previously_indexed),
                "indexed case must start with a real spec contract"
            );
            std::fs::write(
                root.join("openapi.yaml"),
                "x".repeat(crate::index_limits::DEFAULT_MAX_SOURCE_FILE_BYTES as usize + 1),
            )
            .unwrap();
            std::fs::write(
                root.join("src/a.js"),
                "export function helper() { return 99; }\n",
            )
            .unwrap();
            std::fs::write(
                root.join("src/new.js"),
                "export function addedAfterStop() {}\n",
            )
            .unwrap();
            std::fs::remove_file(root.join("src/c.js")).unwrap();
            let watcher = CodeWatcher::new(&db, &root, "test");
            let pending = watcher
                .attempt_reconciliation(
                    &store,
                    &uid,
                    &format!("file://{}", root.display()),
                    None,
                    0,
                )
                .unwrap();
            assert!(
                pending.is_none(),
                "policy-excluded spec must not keep all startup edits owed (indexed={previously_indexed})"
            );
            let names = repo_symbol_names(&store, &uid);
            assert!(names.contains("addedAfterStop"));
            assert!(!names.contains("gamma"));
            assert!(
                store
                    .list_contracts(Some(&uid))
                    .unwrap()
                    .iter()
                    .all(|contract| contract.source_path != "openapi.yaml"),
                "policy-excluded spec must retract its old contracts"
            );
            let (_, fresh) = crate::index::index_directory_in_memory(
                &root,
                "test",
                &format!("file://{}", root.display()),
                "fresh",
            )
            .unwrap();
            let helper = store
                .lookup_symbol(&uid_of(&store, &uid, "helper"))
                .unwrap();
            let expected = fresh
                .lookup_symbol(&uid_of(&fresh, &uid, "helper"))
                .unwrap();
            assert_eq!(
                helper.content_hash, expected.content_hash,
                "stopped-window edit must match fresh indexing"
            );
            assert_eq!(
                code_startup_batches(&db, &root, &store),
                0,
                "excluded spec must not cause perpetual replay"
            );
        }
    }

    #[test]
    fn known_spec_guard_checks_each_unique_input_once_and_retries_git_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let mut spec = String::from("openapi: 3.0.0\ninfo: { title: t, version: '1' }\npaths:\n");
        for i in 0..400 {
            spec.push_str(&format!(
                "  /operation/{i}:\n    get:\n      responses: {{ '200': {{ description: ok }} }}\n"
            ));
        }
        std::fs::write(root.join("openapi.yaml"), spec).unwrap();
        std::fs::write(
            root.join("helper.js"),
            "export function helper() { return 1; }\n",
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        let repo_url = format!("file://{}", root.display());
        let (_, store) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "initial").unwrap();
        let uid = nestweaver_schema::repo_uid("test", &repo_url);
        assert_eq!(
            store.list_contracts(Some(&uid)).unwrap().len(),
            400,
            "actual contract population precondition"
        );
        let watcher = CodeWatcher::new(dir.path().join("watch.lbug"), &root, "test");
        let reader = watcher.reader_for(&repo_url).unwrap();
        for prepared in [false, true] {
            std::fs::write(
                root.join("helper.js"),
                format!(
                    "export function helper() {{ return {}; }}\n",
                    if prepared { 3 } else { 2 }
                ),
            )
            .unwrap();
            let plan = crate::index::prepare_watcher_contract_derivation(&reader, &uid, &repo_url)
                .unwrap();
            known_spec_guard_witness::reset();
            let outcome = watcher
                .process_batch_with_plan(
                    &store,
                    &uid,
                    &repo_url,
                    &[root.join("helper.js")],
                    &crate::index::FileSystemIndexEpilogueIo,
                    prepared.then_some(&plan),
                    true,
                    true,
                    || {},
                )
                .unwrap();
            assert!(matches!(outcome, WatchBatchOutcome::Published { .. }));
            assert_eq!(
                known_spec_guard_witness::counts("openapi.yaml"),
                (1, 1),
                "one unique spec admission/read, including shared prepared plan"
            );
        }
        // An incomplete Git directory represents a transiently unavailable
        // repository boundary without altering PATH or another test's environment.
        std::fs::create_dir(root.join(".git")).unwrap();
        let outcome = watcher
            .process_batch_with_io(
                &store,
                &uid,
                &repo_url,
                &[root.join("helper.js")],
                &crate::index::FileSystemIndexEpilogueIo,
            )
            .expect("Git admission failure must remain a retryable batch outcome");
        assert!(matches!(outcome, WatchBatchOutcome::Skipped { .. }));
    }

    #[test]
    fn postcommit_parse_cache_failure_notifies_and_replays_after_repair() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let watcher = CodeWatcher::new(&db, &root, "test");
        let cache = crate::sidecar_path(&db, ".parsed_cache.bin");
        let log = crate::parsed_cache::log_path(&cache);
        if log.exists() {
            std::fs::remove_file(&log).unwrap();
        }
        crate::parsed_cache::forget_log_length(&cache);
        std::fs::create_dir(&log).unwrap();
        let helper = root.join("src/a.js");
        let source = "export function helper() { return 101; }\n";
        std::fs::write(&helper, source).unwrap();
        let notifications = std::sync::atomic::AtomicUsize::new(0);
        let outcome = watcher
            .process_batch_and_notify(
                &store,
                &uid,
                &format!("file://{}", root.display()),
                &[helper],
                &crate::index::FileSystemIndexEpilogueIo,
                Some(&|| {
                    notifications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert!(matches!(
            outcome,
            WatchBatchOutcome::PublishedPending { .. }
        ));
        assert!(!store.is_index_publication_dirty());
        assert_eq!(notifications.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(watcher.resolution_debt_path(&uid).exists());
        std::fs::remove_dir(&log).unwrap();
        assert!(
            watcher
                .attempt_reconciliation(
                    &store,
                    &uid,
                    &format!("file://{}", root.display()),
                    None,
                    0
                )
                .unwrap()
                .is_none()
        );
        assert!(!watcher.resolution_debt_path(&uid).exists());
        let parsed = crate::parsed_cache::ParsedCache::load(&cache);
        assert!(
            parsed.get(&crate::hash::blake3_hex(source)).is_some(),
            "recovery must repair missing parse evidence despite current graph content hash"
        );
    }

    #[test]
    fn postcommit_evidence_debt_persistence_failure_keeps_retry_paths_after_repair() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let watcher = CodeWatcher::new(&db, &root, "test");
        let cache = crate::sidecar_path(&db, ".parsed_cache.bin");
        let log = crate::parsed_cache::log_path(&cache);
        if log.exists() {
            std::fs::remove_file(&log).unwrap();
        }
        crate::parsed_cache::forget_log_length(&cache);
        std::fs::create_dir(&log).unwrap();
        let debt = watcher.resolution_debt_path(&uid);
        std::fs::create_dir(&debt).unwrap();
        let helper = root.join("src/a.js");
        let source = "export function helper() { return 202; }\n";
        std::fs::write(&helper, source).unwrap();
        let repo_url = format!("file://{}", root.display());
        let notifications = std::sync::atomic::AtomicUsize::new(0);
        let outcome = watcher
            .process_batch_and_notify(
                &store,
                &uid,
                &repo_url,
                &[helper],
                &crate::index::FileSystemIndexEpilogueIo,
                Some(&|| {
                    notifications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert!(matches!(
            outcome,
            WatchBatchOutcome::PublishedPending { .. }
        ));
        assert!(!store.is_index_publication_dirty());
        assert_eq!(notifications.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            store
                .list_file_hashes_by_repo(&uid)
                .unwrap()
                .into_iter()
                .find(|(path, _)| path == "src/a.js")
                .unwrap()
                .1,
            crate::hash::blake3_hex(source),
            "committed content hash precondition"
        );
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_some(),
            "actual obstruction must keep repair owed across a retry"
        );
        std::fs::remove_dir(&log).unwrap();
        std::fs::remove_dir(&debt).unwrap();
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 1)
                .unwrap()
                .is_none()
        );
        let parsed = crate::parsed_cache::ParsedCache::load(&cache);
        assert!(
            parsed.get(&crate::hash::blake3_hex(source)).is_some(),
            "retry memory must repair parse evidence after persistence failure despite current source hash"
        );
        assert!(
            watcher
                .startup_drift(&store, &uid, &repo_url)
                .unwrap()
                .replay
                .is_empty(),
            "successful repair clears both durable and in-memory replay debt"
        );
    }

    #[test]
    fn cold_watcher_repairs_committed_cache_debt_without_another_source_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let source = "export function coldHelper() { return 303; }\n";
        std::fs::write(root.join("helper.js"), source).unwrap();
        let db = dir.path().join("graph.lbug");
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let cache = crate::sidecar_path(&db, ".parsed_cache.bin");
        let log = crate::parsed_cache::log_path(&cache);
        std::fs::create_dir(&log).unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let watcher = CodeWatcher::new(&db, &root, "test")
            .with_reconcile_retry_base(Duration::from_millis(20))
            .with_ready_callback(move || {
                let _ = ready_tx.send(());
            });
        let stop = watcher.shutdown_handle();
        let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let published_generations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_generations = Arc::clone(&published_generations);
        let observed_store = Arc::clone(&store);
        let count = Arc::clone(&notifications);
        let running = Arc::clone(&store);
        let handle = std::thread::spawn(move || {
            watcher.run_with_store(
                running,
                Some(Box::new(move || {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    observed_generations
                        .lock()
                        .unwrap()
                        .push(observed_store.graph_generation());
                })),
            )
        });
        let ready = ready_rx.recv_timeout(Duration::from_secs(10));
        if ready.is_err() {
            stop.stop();
            let result = handle.join();
            panic!("cold watcher never became ready: {ready:?}, {result:?}");
        }
        let uid = nestweaver_schema::repo_uid("test", &format!("file://{}", root.display()));
        let committed = repo_symbol_names(&store, &uid).contains("coldHelper");
        // The obstruction is outside the subscribed source tree. Its removal
        // cannot supply the source event that formerly hid this retry hole.
        std::fs::remove_dir(&log).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let hash = crate::hash::blake3_hex(source);
        let mut repaired = false;
        while Instant::now() < deadline && !handle.is_finished() {
            if crate::parsed_cache::ParsedCache::load(&cache)
                .get(&hash)
                .is_some()
            {
                repaired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.stop();
        let result = handle.join().unwrap();
        assert!(
            committed,
            "initial graph must really commit before readiness"
        );
        assert!(notifications.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        let generations = published_generations.lock().unwrap();
        let first = generations.first().unwrap();
        assert_eq!(
            generations
                .iter()
                .filter(|generation| *generation == first)
                .count(),
            1,
            "initial clean publication is notified exactly once, independently of subsequent repair commits"
        );
        assert!(
            result.is_ok(),
            "watcher remains alive until explicit stop: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("helper.js")).unwrap(),
            source
        );
        assert!(
            repaired,
            "cold committed evidence debt must retry while idle, without another source edit"
        );
    }

    #[test]
    fn startup_manifest_save_failure_still_notifies_its_committed_graph() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        assert!(
            crate::manifest::current_manifest_snapshot(&store, &db).is_ok(),
            "real valid manifest predecessor precondition"
        );
        std::fs::write(
            root.join("src/a.js"),
            "export function helper() { return 404; }\n",
        )
        .unwrap();
        let manifest = crate::manifest::manifest_cache_path(&db);
        let mut watcher = CodeWatcher::new(&db, &root, "test");
        watcher.contract_plan_observer = Some(Arc::new(move || {
            std::fs::remove_file(&manifest).unwrap();
            std::fs::create_dir(&manifest).unwrap();
        }));
        let before = store.graph_generation();
        let notifications = std::sync::atomic::AtomicUsize::new(0);
        let pending = watcher
            .attempt_reconciliation(
                &store,
                &uid,
                &format!("file://{}", root.display()),
                Some(&|| {
                    notifications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
                0,
            )
            .unwrap();
        assert!(
            pending.is_some(),
            "actual manifest obstruction remains owed"
        );
        assert!(
            store.graph_generation() > before,
            "source graph really committed before failing manifest save"
        );
        assert!(!store.is_index_publication_dirty());
        assert_eq!(
            notifications.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "fallible manifest epilogue must not suppress the clean committed graph event"
        );
    }

    #[test]
    fn startup_source_drift_transfers_before_watcher_publication() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let db = dir.path().join("graph.lbug");
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let source = root.join("helper.js");
        std::fs::write(&source, "export function previous() {}").unwrap();
        crate::index::index_directory(&root, &db, "test", &url, "base").unwrap();
        let store = GraphStore::open_or_create(&db).unwrap();
        std::fs::write(&source, "export function updatedSource() {}").unwrap();

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = Arc::clone(&requests);
        let watcher = CodeWatcher::new(&db, &root, "test").with_background_reindex(
            move |_, _, count, source_events, check_head, startup_drift| {
                received
                    .lock()
                    .unwrap()
                    .push((count, source_events, check_head, startup_drift));
                Ok(true)
            },
        );
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &url, None, 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(*requests.lock().unwrap(), [(1, true, false, true)]);
        assert!(
            store
                .lookup_symbols_by_name("updatedSource")
                .unwrap()
                .is_empty(),
            "the watcher must leave publication to the queue after a durable handoff"
        );
        assert_eq!(
            store.lookup_repo(&uid).unwrap().unwrap().indexed_sha,
            "base"
        );
        assert!(!watcher.resolution_debt_path(&uid).exists());
    }

    #[test]
    fn startup_cross_chunk_new_imports_match_fresh_graph_without_duplicate_edges() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        std::fs::write(root.join("src/000_caller.js"), "import { lateTarget } from './zzz_target.js';\nexport function earlyCaller() { return lateTarget(); }\n").unwrap();
        for i in 0..128 {
            std::fs::write(
                root.join(format!("src/filler_{i:03}.js")),
                format!("export function filler_{i}() {{ return {i}; }}\n"),
            )
            .unwrap();
        }
        std::fs::write(root.join("src/zzz_target.js"), "import { earlyCaller } from './000_caller.js';\nexport function lateTarget() { return earlyCaller(); }\n").unwrap();
        let watcher = CodeWatcher::new(&db, &root, "test");
        let repo_url = format!("file://{}", root.display());
        let drift = watcher.startup_drift(&store, &uid, &repo_url).unwrap();
        assert!(drift.replay.len() > 128);
        assert!(drift.replay[0].ends_with("000_caller.js"));
        assert!(drift.replay.last().unwrap().ends_with("zzz_target.js"));
        struct StopAfterLease(ShutdownHandle);
        impl Drop for StopAfterLease {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let paused = CodeWatcher::new(&db, &root, "test");
        let stop = paused.shutdown_handle();
        let factory: WatchMutationLeaseFactory = Arc::new(move |_| {
            Ok(Box::new(StopAfterLease(stop.clone())) as Box<dyn WatchMutationLease>)
        });
        let paused = paused.with_mutation_lease_factory(factory);
        assert!(
            paused
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .is_err()
        );
        assert!(
            repo_symbol_names(&store, &uid).contains("earlyCaller"),
            "first bounded chunk really committed before stop"
        );
        assert_eq!(
            store
                .callees_of(&uid_of(&store, &uid, "earlyCaller"))
                .unwrap()
                .iter()
                .filter(|symbol| symbol.name == "lateTarget")
                .count(),
            0
        );
        let resumed = watcher.startup_drift(&store, &uid, &repo_url).unwrap();
        assert!(
            resumed
                .replay
                .iter()
                .any(|path| path.ends_with("000_caller.js")),
            "durable resolution debt restores earlier caller despite current source hash"
        );
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        let (_, fresh) =
            crate::index::index_directory_in_memory(&root, "test", &repo_url, "fresh").unwrap();
        for (caller, target) in [("earlyCaller", "lateTarget"), ("lateTarget", "earlyCaller")] {
            let expected = fresh.callees_of(&uid_of(&fresh, &uid, caller)).unwrap();
            assert_eq!(
                expected.iter().filter(|s| s.name == target).count(),
                1,
                "fresh graph precondition"
            );
            let actual = store.callees_of(&uid_of(&store, &uid, caller)).unwrap();
            assert_eq!(
                actual.iter().filter(|s| s.name == target).count(),
                1,
                "cross-chunk edge must exist exactly once: {caller}->{target}"
            );
            assert_eq!(
                actual.into_iter().map(|s| s.uid).collect::<HashSet<_>>(),
                expected.into_iter().map(|s| s.uid).collect::<HashSet<_>>()
            );
        }
        assert_eq!(code_startup_batches(&db, &root, &store), 0);
    }

    fn repo_symbol_names(store: &GraphStore, r_uid: &str) -> HashSet<String> {
        store
            .lookup_symbols_by_repo(r_uid)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.name)
            .collect()
    }

    fn repo_file_paths(store: &GraphStore, r_uid: &str) -> HashSet<String> {
        store
            .list_files_by_repo(r_uid)
            .unwrap()
            .into_iter()
            .map(|(_, path)| path)
            .collect()
    }

    /// nw-664: the code watcher only snapshotted a COLD repo. For an indexed
    /// one, sources created, edited or deleted while no watcher ran (daemon
    /// down, laptop asleep, a crash) produced events nobody received, and the
    /// graph stayed stale until the file was touched again or a manual
    /// `index` ran. Startup must reconcile all three before readiness.
    #[test]
    fn code_watcher_startup_reconciles_sources_changed_while_no_watcher_ran() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);

        // The gap: nothing is watching while these land on disk.
        std::fs::write(
            root.join("src/d.js"),
            "export function delta() { return 4; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/a.js"),
            "export function helperEdited() { return 8; }\n",
        )
        .unwrap();
        std::fs::remove_file(root.join("src/c.js")).unwrap();

        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        assert!(code_startup_batches(&db_path, &root, &store) > 0);

        let names = repo_symbol_names(&store, &uid);
        assert!(
            names.contains("delta"),
            "a source created while no watcher ran must be ingested before ready: {names:?}"
        );
        assert!(
            names.contains("helperEdited") && !names.contains("helper"),
            "an edit made while no watcher ran must be ingested before ready: {names:?}"
        );
        assert!(
            !names.contains("gamma") && !repo_file_paths(&store, &uid).contains("src/c.js"),
            "a source deleted while no watcher ran must leave the graph: {names:?}"
        );
        assert!(
            names.contains("alpha"),
            "counterweight: untouched b.js stays"
        );

        // Counterweight: once reconciled, the next start finds nothing to do.
        assert_eq!(code_startup_batches(&db_path, &root, &store), 0);
    }

    /// nw-664 counterweight: an unchanged indexed repo publishes nothing at
    /// startup — no batch, no re-parse, no new graph generation.
    #[test]
    fn code_watcher_startup_over_an_unchanged_repo_runs_no_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, _uid) = index_fixture_repo_on_disk(&dir, &[]);
        // A stat-only change (content identical) must not replay either.
        let a = root.join("src/a.js");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&a)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let generation = store.graph_generation();
        assert_eq!(code_startup_batches(&db_path, &root, &store), 0);
        assert_eq!(store.graph_generation(), generation);
    }

    /// nw-664 / nw-651: a partial scan is not a deletion. Sources under a
    /// subdirectory the walk cannot read stay in the graph, while a genuine
    /// deletion elsewhere in the same scan is still reconciled.
    #[cfg(unix)]
    #[test]
    fn code_watcher_startup_keeps_sources_in_an_unreadable_subdirectory() {
        use std::os::unix::fs::PermissionsExt;
        // Root reads through 0o000, so the fixture cannot lock it out.
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(
            &dir,
            &[(
                "locked/hidden.js",
                "export function hidden() { return 1; }\n",
            )],
        );
        std::fs::remove_file(root.join("src/c.js")).unwrap();
        let locked = root.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            code_startup_batches(&db_path, &root, &store)
        }));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        started.unwrap();
        let names = repo_symbol_names(&store, &uid);
        assert!(
            names.contains("hidden"),
            "an unreadable subdirectory must not be replayed as a deletion: {names:?}"
        );
        assert!(
            !names.contains("gamma"),
            "a real deletion in the same scan is still reconciled: {names:?}"
        );
        assert!(
            crate::manifest::manifest_debt_revision(&db_path)
                .unwrap()
                .is_some(),
            "incomplete manifest enumeration must retain durable debt"
        );
        assert!(crate::manifest::current_manifest_snapshot(&store, &db_path).is_err());
        let generation = store.graph_generation();
        assert_eq!(code_startup_batches(&db_path, &root, &store), 0);
        assert_eq!(store.graph_generation(), generation);
    }

    /// notify 9 on Linux reports a directory it cannot watch to the handler
    /// instead of failing `watch`. It must be disclosed at start (an ignored
    /// one stays silent), edits elsewhere must still land, and making the
    /// directory readable again must start watching it without a restart.
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn code_watch_limit_is_disclosed_even_under_ignored_directory_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("node_modules/new")).unwrap();
        let db = dir.path().join("brain.lbug");
        let mut watcher = CodeWatcher::new(&db, &root, "test");
        let failed = root.join("node_modules/new");
        watcher.sync_unwatched_dirs(
            "test",
            &[(failed, crate::watch_tree::WATCH_LIMIT_DETAIL.to_string())],
            false,
        );
        assert!(
            code_debt(&db)
                .iter()
                .any(|(_, reason)| reason.contains("fs.inotify.max_user_watches"))
        );
        watcher.sync_unwatched_dirs("test", &[], false);
        assert!(
            !code_debt(&db)
                .iter()
                .any(|(_, reason)| reason.contains("fs.inotify.max_user_watches"))
        );
    }

    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn code_watcher_recovers_a_reported_unwatchable_directory_after_chmod() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(
            &dir,
            &[(
                "locked/hidden.js",
                "export function hidden() { return 1; }\n",
            )],
        );
        let locked = root.join("locked");
        let ignored = root.join("node_modules");
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&ignored, std::fs::Permissions::from_mode(0o000)).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (stop, handle) = spawn_live_code_watcher(
                CodeWatcher::new(&db_path, &root, "test"),
                store.clone(),
                100,
            );
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let locked_key = locked.to_string_lossy().into_owned();
                let ignored_key = ignored.to_string_lossy().into_owned();
                let disclosed = |key: &str| {
                    code_debt(&db_path)
                        .iter()
                        .any(|(path, reason)| path == key && reason.contains("cannot watch"))
                };
                wait_until("the unwatchable directory to be disclosed", || {
                    disclosed(&locked_key)
                });
                assert!(
                    !code_debt(&db_path)
                        .iter()
                        .any(|(path, _)| *path == ignored_key),
                    "an ignored unreadable directory is not a debt row: {:?}",
                    code_debt(&db_path)
                );
                std::fs::write(
                    root.join("src/a.js"),
                    "export function helperLive() { return 9; }\n",
                )
                .unwrap();
                wait_until("an edit in a watched directory to land", || {
                    repo_symbol_names(&store, &uid).contains("helperLive")
                });

                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
                std::fs::write(
                    locked.join("revived.js"),
                    "export function revivedLive() { return 2; }\n",
                )
                .unwrap();
                wait_until("a source written once the directory is readable", || {
                    repo_symbol_names(&store, &uid).contains("revivedLive")
                });
                // Its own watch, not the adoption pass, carries later edits.
                std::fs::write(
                    locked.join("revived.js"),
                    "export function revivedEdited() { return 3; }\n",
                )
                .unwrap();
                wait_until("a later edit in the recovered directory to land", || {
                    repo_symbol_names(&store, &uid).contains("revivedEdited")
                });
                wait_until("the disclosure to clear", || !disclosed(&locked_key));
                assert!(
                    !code_debt(&db_path)
                        .iter()
                        .any(|(path, _)| *path == ignored_key),
                    "the ignored directory is still undisclosed"
                );
            }));
            stop.stop();
            let joined = handle.join().unwrap();
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            joined.unwrap();
        }));
        for dir in [&locked, &ignored] {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// notify 9 sends the error for a directory it cannot watch right after
    /// the event for the directory's creation. An error inside a debounce
    /// window must neither end the window nor discard the paths already
    /// collected: an edit made just before it must still land.
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn code_watcher_keeps_the_batch_when_notify_reports_an_error_mid_window() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let made_locked = root.join("made/locked");
        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir(staging.path().join("loopy")).unwrap();
        std::os::unix::fs::symlink("..", staging.path().join("loopy/back")).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // A window far longer than the writes below, so they share it.
            let (stop, handle) = spawn_live_code_watcher(
                CodeWatcher::new(&db_path, &root, "test"),
                store.clone(),
                1500,
            );
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                std::fs::write(
                    root.join("src/a.js"),
                    "export function beforeError() { return 1; }\n",
                )
                .unwrap();
                std::fs::create_dir(root.join("made")).unwrap();
                std::fs::DirBuilder::new()
                    .mode(0o000)
                    .create(&made_locked)
                    .unwrap();
                wait_until("an edit made before the error in its window", || {
                    repo_symbol_names(&store, &uid).contains("beforeError")
                });
                let made_key = made_locked.to_string_lossy().into_owned();
                wait_until("the directory found unreadable to be disclosed", || {
                    code_debt(&db_path)
                        .iter()
                        .any(|(path, reason)| *path == made_key && reason.contains("cannot watch"))
                });
                // Same shape with a symlink loop. The directory is built
                // OUTSIDE the repo with its link in place and renamed in, so
                // notify's walk of the moved-in directory meets the loop (a
                // link created after the directory is not walked).
                std::fs::write(
                    root.join("src/b.js"),
                    "export function beforeLoop() { return 2; }\n",
                )
                .unwrap();
                std::fs::rename(staging.path().join("loopy"), root.join("loopy")).unwrap();
                wait_until("an edit made before a loop error in its window", || {
                    repo_symbol_names(&store, &uid).contains("beforeLoop")
                });
            }));
            stop.stop();
            let joined = handle.join().unwrap();
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            joined.unwrap();
        }));
        let _ = std::fs::set_permissions(&made_locked, std::fs::Permissions::from_mode(0o755));
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// nw-651 on Linux (PR #431 CI): notify's inotify backend fails the
    /// WHOLE recursive watch on the first subdirectory it cannot watch, so a
    /// repo holding one unreadable directory had no code watcher at all —
    /// every live edit silently lost. The seam fails the subscription the
    /// way inotify does (FSEvents never would). Startup must proceed, the
    /// unreadable directory must be disclosed and its sources kept, and
    /// edits elsewhere — including in a directory created afterwards — must
    /// still land.
    #[cfg(unix)]
    #[test]
    fn code_watcher_stays_live_when_a_subdirectory_cannot_be_watched() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(
            &dir,
            &[(
                "locked/hidden.js",
                "export function hidden() { return 1; }\n",
            )],
        );
        let locked = root.join("locked");
        // An ignored unreadable directory (a container's data dir under a
        // SKIP_DIRS name) is no loss, so it is not a debt row.
        let ignored = root.join("node_modules");
        std::fs::create_dir_all(&ignored).unwrap();
        let fresh_locked = root.join("fresh_locked");
        let restore = || {
            for dir in [&locked, &ignored, &fresh_locked] {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
            }
        };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&ignored, std::fs::Permissions::from_mode(0o000)).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // On Linux this is REAL inotify failing on the unreadable
            // directory; elsewhere the seam fails the way it does.
            let watcher = CodeWatcher::new(&db_path, &root, "test");
            #[cfg(not(target_os = "linux"))]
            let watcher = watcher.emulating_inotify_watch();
            let (stop, handle) = spawn_live_code_watcher(watcher, store.clone(), 100);
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let locked_key = locked.to_string_lossy().into_owned();
                let disclosed = || {
                    code_debt(&db_path).iter().any(|(path, reason)| {
                        *path == locked_key && reason.contains("cannot watch")
                    })
                };
                assert!(
                    disclosed(),
                    "the unwatchable directory must be disclosed: {:?}",
                    code_debt(&db_path)
                );
                let ignored_key = ignored.to_string_lossy().into_owned();
                assert!(
                    !code_debt(&db_path)
                        .iter()
                        .any(|(path, _)| *path == ignored_key),
                    "an ignored unreadable directory is not a debt row: {:?}",
                    code_debt(&db_path)
                );

                std::fs::write(
                    root.join("src/a.js"),
                    "export function helperLive() { return 9; }\n",
                )
                .unwrap();
                wait_until("an edit in a watched directory to land", || {
                    repo_symbol_names(&store, &uid).contains("helperLive")
                });
                std::fs::create_dir(root.join("fresh")).unwrap();
                std::fs::write(
                    root.join("fresh/born.js"),
                    "export function bornLive() { return 1; }\n",
                )
                .unwrap();
                wait_until("a source in a directory created later to land", || {
                    repo_symbol_names(&store, &uid).contains("bornLive")
                });
                // Its own watch, not only the create event, carries later edits.
                std::fs::write(
                    root.join("fresh/born.js"),
                    "export function bornEdited() { return 2; }\n",
                )
                .unwrap();
                wait_until("a later edit in the new directory to land", || {
                    repo_symbol_names(&store, &uid).contains("bornEdited")
                });

                // Deleted and re-created within one debounce window: the new
                // directory needs a watch of its own again.
                std::fs::remove_dir_all(root.join("fresh")).unwrap();
                std::fs::create_dir(root.join("fresh")).unwrap();
                std::fs::write(
                    root.join("fresh/again.js"),
                    "export function againLive() { return 3; }\n",
                )
                .unwrap();
                wait_until("a source in the re-created directory to land", || {
                    repo_symbol_names(&store, &uid).contains("againLive")
                });
                std::thread::sleep(Duration::from_millis(300));
                std::fs::write(
                    root.join("fresh/again.js"),
                    "export function againEdited() { return 4; }\n",
                )
                .unwrap();
                wait_until("a later edit in the re-created directory to land", || {
                    repo_symbol_names(&store, &uid).contains("againEdited")
                });

                // Discovered live: disclosed when it appears unreadable, and
                // retried (and cleared) once its permissions are fixed.
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o000)
                    .create(&fresh_locked)
                    .unwrap();
                let fresh_key = fresh_locked.to_string_lossy().into_owned();
                let fresh_disclosed = || {
                    code_debt(&db_path)
                        .iter()
                        .any(|(path, _)| *path == fresh_key)
                };
                wait_until(
                    "a directory found unreadable live to be disclosed",
                    fresh_disclosed,
                );
                std::fs::set_permissions(&fresh_locked, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                wait_until("its row to clear once it is watchable", || {
                    !fresh_disclosed()
                });
                assert!(
                    repo_symbol_names(&store, &uid).contains("hidden"),
                    "an unwatchable directory's sources are never deleted"
                );
                assert!(
                    disclosed(),
                    "published live batches must not clear the directory's row"
                );
            }));
            stop.stop();
            let joined = handle.join().unwrap();
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            joined.unwrap();
        }));
        restore();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    /// Review of 8adb6a5c: a change in the subscription's unwatched
    /// directories replaces only those rows — the rest of the repo's debt
    /// (re-derived by the startup reconciliation) is never wiped first.
    #[test]
    fn unwatched_dir_rows_merge_into_the_code_debt() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("graph.lbug");
        let root = dir.path().join("repo");
        let owed = nestweaver_parser::SkippedFile::new(
            root.join("src/a.js").to_string_lossy().into_owned(),
            nestweaver_parser::SkipReasonCode::Other,
            "owed".to_string(),
        );
        crate::index_md::record_code_reconciliation_debt(&db_path, &root, vec![owed]);
        let row = |dir: &str| {
            nestweaver_parser::SkippedFile::new(
                root.join(dir).to_string_lossy().into_owned(),
                nestweaver_parser::SkipReasonCode::ReadError,
                unwatched_dir_reason("Permission denied"),
            )
        };
        let paths = || {
            code_debt(&db_path)
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        };
        let key = |rel: &str| root.join(rel).to_string_lossy().into_owned();
        crate::index_md::record_code_unwatched_dirs(&db_path, &root, vec![row("locked")]);
        assert_eq!(paths(), vec![key("locked"), key("src/a.js")]);
        crate::index_md::record_code_unwatched_dirs(&db_path, &root, Vec::new());
        assert_eq!(
            paths(),
            vec![key("src/a.js")],
            "only the unwatched row goes"
        );
    }

    #[test]
    fn verified_git_startup_replays_last_deleted_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let file = root.join("only.js");
        std::fs::write(&file, "export function lastSource() {}\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "only.js"]);
        git(&["commit", "-qm", "initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        let url = format!("file://{}", root.display());
        let uid = nestweaver_schema::repo_uid("test", &url);
        let db = dir.path().join("graph.lbug");
        crate::index::index_directory(&root, &db, "test", &url, &head).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        assert!(repo_symbol_names(&store, &uid).contains("lastSource"));
        std::fs::remove_file(&file).unwrap();
        let failed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&failed);
        let watcher = CodeWatcher::new(&db, &root, "test").with_mutation_lease_factory(Arc::new(
            move |label| {
                if label == "watch_code_batch" && !flag.swap(true, Ordering::SeqCst) {
                    anyhow::bail!("forced publication conflict");
                }
                Ok(Box::new(()) as Box<dyn WatchMutationLease>)
            },
        ));
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &url, None, 0)
                .unwrap()
                .is_some()
        );
        assert!(repo_symbol_names(&store, &uid).contains("lastSource"));
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &url, None, 1)
                .unwrap()
                .is_none()
        );
        assert!(!repo_symbol_names(&store, &uid).contains("lastSource"));
        assert_eq!(code_startup_batches(&db, &root, &store), 0);
    }

    #[cfg(unix)]
    #[test]
    fn verified_plain_directory_startup_replays_last_deleted_sources() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        std::fs::remove_dir_all(root.join("src")).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        assert!(code_startup_batches(&db, &root, &store) > 0);
        assert!(repo_file_paths(&store, &uid).is_empty());
        assert_eq!(code_startup_batches(&db, &root, &store), 0);
    }

    #[cfg(unix)]
    #[test]
    fn replaced_plain_directory_never_authorizes_empty_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        std::fs::rename(&root, dir.path().join("original")).unwrap();
        std::fs::create_dir(&root).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let watcher = CodeWatcher::new(&db, &root, "test");
        let url = format!("file://{}", root.display());
        let drift = watcher.startup_drift(&store, &uid, &url).unwrap();
        assert!(drift.replay.is_empty());
        assert!(repo_symbol_names(&store, &uid).contains("gamma"));
    }

    #[test]
    fn skipped_retry_remembers_source_files_but_not_directory_events() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("made/locked")).unwrap();
        std::fs::create_dir(root.join("directory.js")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let watcher = CodeWatcher::new(dir.path().join("db.lbug"), &root, "test");
        let deleted = root.join("deleted.js");
        let edited = root.join("edited.js");
        std::fs::write(&edited, "export function edited() {}\n").unwrap();
        watcher.remember_skipped_paths(&[
            root.join("made"),
            root.join("directory.js"),
            dir.path().join("outside.js"),
            deleted.clone(),
            edited.clone(),
        ]);
        assert_eq!(
            *watcher.committed_replay_paths.lock().unwrap(),
            vec![deleted, edited]
        );
    }

    #[test]
    fn skipped_event_retry_uses_recreated_current_source() {
        let dir = tempfile::tempdir().unwrap();
        let (db, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db).unwrap());
        let watcher = CodeWatcher::new(&db, &root, "test");
        let file = root.join("src/c.js");
        std::fs::remove_file(&file).unwrap();
        watcher.remember_skipped_paths(std::slice::from_ref(&file));
        std::fs::write(&file, "export function recreated() {}\n").unwrap();
        let url = format!("file://{}", root.display());
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &url, None, 0)
                .unwrap()
                .is_none()
        );
        let names = repo_symbol_names(&store, &uid);
        assert!(names.contains("recreated"));
        assert!(!names.contains("gamma"));
        assert!(watcher.committed_replay_paths.lock().unwrap().is_empty());
    }

    #[test]
    fn missing_path_proof_rejects_links_and_accepts_absence() {
        let dir = tempfile::tempdir().unwrap();
        assert!(verified_missing_path(
            dir.path(),
            Path::new("src/only.js"),
            &mut HashMap::new()
        ));
        assert!(!verified_missing_path(
            dir.path(),
            Path::new("../outside"),
            &mut HashMap::new()
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), dir.path().join("alias")).unwrap();
            assert!(!verified_missing_path(
                dir.path(),
                Path::new("alias/missing.js"),
                &mut HashMap::new()
            ));
        }
    }

    /// nw-664 / nw-287: a scan that finds no files at all (unmounted, emptied)
    /// is not evidence that every source was deleted.
    #[test]
    fn code_watcher_startup_never_infers_deletions_from_an_empty_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        std::fs::remove_dir_all(root.join("src")).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        // Simulate an older registration with no physical directory proof.
        let tx = store.begin_transaction().unwrap();
        GraphStore::set_repo_directory_provenance_on(&tx, &uid, None).unwrap();
        store.commit_transaction(&tx).unwrap();
        assert_eq!(code_startup_batches(&db_path, &root, &store), 0);
        assert!(repo_symbol_names(&store, &uid).contains("gamma"));
    }

    /// nw-664: a source no watcher batch can graph (here unparsable) is absent
    /// by design. Startup tries it once, then must not replay it on every
    /// start; once it changes it is tried again.
    #[test]
    fn code_watcher_startup_does_not_replay_a_source_that_cannot_be_graphed() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let broken = root.join("src/broken.js");
        std::fs::write(&broken, "}}} ((( @@@ %%% ;;\n").unwrap();
        assert!(code_startup_batches(&db_path, &root, &store) > 0);
        assert!(!repo_file_paths(&store, &uid).contains("src/broken.js"));
        assert_eq!(
            code_startup_batches(&db_path, &root, &store),
            0,
            "an unchanged source that cannot be graphed must not be replayed per start"
        );

        // Counterweight: fixed while no watcher ran, it is replayed and lands.
        std::fs::write(&broken, "export function mended() { return 1; }\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&broken)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert!(code_startup_batches(&db_path, &root, &store) > 0);
        assert!(repo_symbol_names(&store, &uid).contains("mended"));
    }

    /// nw-664: a failed startup replay must not be dropped after a log line.
    /// The watcher still becomes ready and keeps watching, discloses the debt
    /// in the status sidecar nw-653 introduced, retries with backoff, and
    /// clears the disclosure once the retry lands.
    #[test]
    fn failed_code_startup_reconciliation_is_disclosed_and_retried_until_it_lands() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        std::fs::write(
            root.join("src/d.js"),
            "export function delta() { return 4; }\n",
        )
        .unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());

        // The first replay fails at its batch lease; later ones succeed.
        let failed_once = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&failed_once);
        let factory: WatchMutationLeaseFactory = Arc::new(move |label: &'static str| {
            if label == "watch_code_batch" && !flag.swap(true, Ordering::SeqCst) {
                anyhow::bail!("injected replay failure");
            }
            Ok(Box::new(()) as Box<dyn WatchMutationLease>)
        });
        let pending = |db: &Path| {
            crate::index_md::load_skipped_notes_sidecar(db)
                .reconciliation_pending
                .into_values()
                .flatten()
                .map(|file| (file.path, file.reason))
                .collect::<Vec<_>>()
        };

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let watcher = CodeWatcher::new(&db_path, &root, "test")
            .with_mutation_lease_factory(factory)
            .with_reconcile_retry_base(Duration::from_millis(300))
            .with_ready_callback(move || {
                let _ = ready_tx.send(());
            });
        let stop = watcher.shutdown_handle();
        let running = store.clone();
        let handle = std::thread::spawn(move || watcher.run_with_store(running, None));

        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("a failed reconciliation must not prevent readiness");
        assert!(
            failed_once.load(Ordering::SeqCst),
            "the injected failure ran"
        );
        let owed = pending(&db_path);
        assert_eq!(
            owed.iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            vec![root.join("src/d.js").to_string_lossy().into_owned()],
            "the owed reconciliation must be disclosed in status"
        );
        assert!(
            owed[0]
                .1
                .starts_with(crate::index_md::WATCH_RECONCILIATION_PENDING_REASON)
                && owed[0].1.contains("code watcher"),
            "{:?}",
            owed[0].1
        );
        assert_eq!(
            crate::index_md::skipped_notes_status_json(Some(&db_path)).0["reconciliation_pending"],
            serde_json::json!(1)
        );
        // Code debt is disclosed as pending reconciliation, never as a
        // "skipped note".
        assert!(
            crate::index_md::load_skipped_notes_sidecar(&db_path)
                .skipped
                .is_empty(),
            "code watcher debt must stay out of the skipped-notes list"
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        while !pending(&db_path).is_empty() {
            assert!(
                !handle.is_finished(),
                "the watcher must keep running after a failed reconciliation"
            );
            assert!(
                Instant::now() < deadline,
                "the reconciliation was never retried"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.stop();
        handle.join().unwrap().unwrap();
        assert!(
            repo_symbol_names(&store, &uid).contains("delta"),
            "the retry must ingest the source"
        );
    }

    fn code_debt(db_path: &Path) -> Vec<(String, String)> {
        let mut owed: Vec<(String, String)> = crate::index_md::load_skipped_notes_sidecar(db_path)
            .reconciliation_pending
            .into_values()
            .flatten()
            .map(|file| (file.path, file.reason))
            .collect();
        owed.sort();
        owed
    }

    /// nw-664 review: one source the watcher cannot read must not block the
    /// rest of the startup reconciliation. Before, a read error counted as
    /// drift and the batch turned it into `Skipped` for EVERY path, so the
    /// real lost edit next to it never landed and the replay was retried
    /// forever. Now the unreadable file is left as the graph has it and
    /// disclosed, the rest lands, and no retry is owed. (Python: it cannot
    /// contribute a contract, so the contract snapshot must not read it
    /// either — see the JS counterpart below.)
    #[cfg(unix)]
    #[test]
    fn code_startup_reconciliation_is_not_blocked_by_an_unreadable_source() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(
            &dir,
            &[
                ("tools/util.py", "def util():\n    return 1\n"),
                ("tools/unchanged.py", "def unchanged():\n    return 1\n"),
                ("tools/locked/hidden.py", "def hidden():\n    return 1\n"),
            ],
        );
        let repo_url = format!("file://{}", root.display());
        std::fs::write(
            root.join("src/b.js"),
            "import { helper } from './a.js';\nexport function alphaEdited() { return helper() + 1; }\n",
        )
        .unwrap();
        let secret = root.join("src/secret.py");
        std::fs::write(&secret, "def secret():\n    return 1\n").unwrap();
        let graphed = root.join("tools/util.py");
        std::fs::write(&graphed, "def util_edited():\n    return 2\n").unwrap();
        let unchanged = root.join("tools/unchanged.py");
        let cached = root.join("src/cached.py");
        std::fs::write(&cached, b"\0\x01\x02").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let (mtime, size) = watcher
            .reader_for(&repo_url)
            .unwrap()
            .file_meta_nanos(Path::new("src/cached.py"))
            .unwrap()
            .unwrap();
        crate::index_md::record_code_unindexable_stamps(
            &db_path,
            &[],
            &[(cached.clone(), code_source_stamp(mtime, size))],
        );
        let locked = root.join("tools/locked");
        let hidden = locked.join("hidden.py");
        watcher.remember_skipped_paths(&[
            secret.clone(),
            graphed.clone(),
            unchanged.clone(),
            cached.clone(),
            hidden.clone(),
            root.join("src/b.js"),
        ]);
        let before_chmod = std::fs::metadata(&unchanged).unwrap();
        for path in [&secret, &graphed, &unchanged, &cached, &locked] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let after_chmod = std::fs::metadata(&unchanged).unwrap();
        assert_eq!(
            before_chmod.modified().unwrap(),
            after_chmod.modified().unwrap()
        );
        assert_eq!(before_chmod.len(), after_chmod.len());
        let attempt = watcher.attempt_reconciliation(&store, &uid, &repo_url, None, 0);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        for path in [&secret, &graphed, &unchanged, &cached] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(
            attempt.unwrap().is_none(),
            "an unreadable source must not leave the reconciliation owed a retry"
        );
        let names = repo_symbol_names(&store, &uid);
        assert!(
            names.contains("alphaEdited"),
            "the real lost edit lands: {names:?}"
        );
        assert!(
            names.contains("util")
                && names.contains("unchanged")
                && names.contains("hidden")
                && !names.contains("secret"),
            "an unreadable source keeps what the graph had: {names:?}"
        );
        let owed = code_debt(&db_path);
        assert_eq!(
            owed.iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            vec![
                cached.to_string_lossy().into_owned(),
                secret.to_string_lossy().into_owned(),
                hidden.to_string_lossy().into_owned(),
                unchanged.to_string_lossy().into_owned(),
                graphed.to_string_lossy().into_owned()
            ],
            "{owed:?}"
        );
        assert!(
            owed.iter()
                .all(|(_, reason)| reason.contains("could not read")),
            "{owed:?}"
        );

        // Readable again: the next start picks both up and the disclosure clears.
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        let names = repo_symbol_names(&store, &uid);
        assert!(
            names.contains("util_edited") && names.contains("secret"),
            "{names:?}"
        );
        assert!(code_debt(&db_path).is_empty());
    }

    /// nw-664 final review (M6): the policy check that runs BEFORE the read
    /// (`source_policy_exclusion` -> `path_has_symlink`) propagated its stat
    /// error, so one listed source the watcher could not `lstat` (EACCES under
    /// a read-only, non-searchable directory) failed the WHOLE drift — the
    /// real lost edits beside it never landed and the attempt was retried on
    /// backoff indefinitely. It is now the same case as an unreadable source:
    /// disclosed, left as the graph has it, the rest reconciled.
    #[cfg(unix)]
    #[test]
    fn an_unstatable_source_does_not_fail_the_startup_drift() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let repo_url = format!("file://{}", root.display());
        std::fs::write(
            root.join("src/b.js"),
            "import { helper } from './a.js';\nexport function alphaEdited() { return helper() + 1; }\n",
        )
        .unwrap();
        // Listable (r) but not searchable (no x): the walk sees `blind.py`,
        // any stat beneath the directory is EACCES.
        let sealed = root.join("sealed");
        std::fs::create_dir_all(&sealed).unwrap();
        let blind = sealed.join("blind.py");
        std::fs::write(&blind, "def blind():\n    return 1\n").unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o444)).unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            watcher.attempt_reconciliation(&store, &uid, &repo_url, None, 0)
        }));
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        let attempt = attempt.unwrap();
        let owed = code_debt(&db_path);
        let outcome = match &attempt {
            Ok(None) => "reconciled".to_string(),
            Ok(Some(_)) => "owed a retry".to_string(),
            Err(error) => format!("refused: {error:#}"),
        };
        assert_eq!(
            outcome, "reconciled",
            "an unstatable source must not leave the reconciliation owed a retry: {owed:?}"
        );
        let names = repo_symbol_names(&store, &uid);
        assert!(
            names.contains("alphaEdited"),
            "the real lost edit lands: {names:?}"
        );
        // Counterweight: it is disclosed, not silently dropped.
        assert_eq!(
            owed.iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            vec![blind.to_string_lossy().into_owned()],
            "{owed:?}"
        );
    }

    /// nw-664 review, the deliberate limit: an unreadable JS/TS/Java source
    /// may be a controller, and the watcher's whole-repo contract plan fails
    /// CLOSED on it (as the full index does) rather than publish a contract
    /// set that silently drops its routes. So a replay cannot land while one
    /// exists: it stays owed and retried, and the disclosure names the
    /// unreadable file as well as the blocked replay.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_contract_language_source_keeps_the_replay_owed_and_disclosed() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let repo_url = format!("file://{}", root.display());
        std::fs::write(
            root.join("src/d.js"),
            "export function delta() { return 4; }\n",
        )
        .unwrap();
        let locked = root.join("src/locked.js");
        std::fs::write(&locked, "export function locked() { return 1; }\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let attempt = watcher.attempt_reconciliation(&store, &uid, &repo_url, None, 0);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(attempt.unwrap().is_some(), "the blocked replay stays owed");
        let owed = code_debt(&db_path);
        let reason_for = |path: &Path| {
            owed.iter()
                .find(|(owed, _)| owed == &*path.to_string_lossy())
                .map(|(_, reason)| reason.clone())
                .unwrap_or_default()
        };
        assert!(reason_for(&locked).contains("could not read"), "{owed:?}");
        assert!(
            reason_for(&root.join("src/d.js")).contains("retrying"),
            "{owed:?}"
        );
        assert!(!repo_symbol_names(&store, &uid).contains("delta"));
    }

    /// nw-664 review: an indexed source rewritten as binary must not block
    /// the replay (it made the batch skip every path). Like the live batch,
    /// the graph keeps its previous symbols and the file is disclosed; a lost
    /// create beside it still lands and no retry is owed.
    #[test]
    fn code_startup_is_not_blocked_by_an_indexed_source_turned_binary() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let repo_url = format!("file://{}", root.display());
        let binary = root.join("src/a.js");
        std::fs::write(&binary, b"export function helper() {}\0\0\n").unwrap();
        std::fs::write(
            root.join("src/d.js"),
            "export function delta() { return 4; }\n",
        )
        .unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        assert!(
            watcher
                .attempt_reconciliation(&store, &uid, &repo_url, None, 0)
                .unwrap()
                .is_none()
        );
        let names = repo_symbol_names(&store, &uid);
        assert!(names.contains("delta"), "{names:?}");
        assert!(names.contains("helper"), "previous symbols kept: {names:?}");
        let owed = code_debt(&db_path);
        assert_eq!(owed.len(), 1, "{owed:?}");
        assert_eq!(owed[0].0, binary.to_string_lossy());
        assert!(owed[0].1.contains("binary"), "{owed:?}");
    }

    /// nw-664 review: a retry owed by a watcher whose repo was removed (or
    /// pruned) meanwhile must not resurrect it: the batch re-creates a missing
    /// Repo node, and would rewrite the debt removal just cleared.
    #[test]
    fn code_startup_retry_does_not_resurrect_a_removed_repo() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let repo_url = format!("file://{}", root.display());
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.bulk_delete_repo_files_and_symbols(&uid).unwrap();
        store.clear_repo_derived_nodes(&uid).unwrap();
        store.delete_repo_node(&uid).unwrap();
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        let next = watcher
            .attempt_reconciliation(&store, &uid, &repo_url, None, 1)
            .unwrap();
        assert!(next.is_none(), "a removed repo is owed nothing");
        assert!(
            store.lookup_repo(&uid).unwrap().is_none(),
            "not resurrected"
        );
        assert!(code_debt(&db_path).is_empty());
    }

    /// nw-664 review: shutdown requested during the startup walk ends the
    /// reconciliation as a refusal — no replay, no debt.
    #[test]
    fn code_startup_reconciliation_honours_a_stop_request() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let repo_url = format!("file://{}", root.display());
        std::fs::write(
            root.join("src/d.js"),
            "export function delta() { return 4; }\n",
        )
        .unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let watcher = CodeWatcher::new(&db_path, &root, "test");
        watcher.shutdown_handle().stop();
        let attempt = watcher.attempt_reconciliation(&store, &uid, &repo_url, None, 0);
        assert!(attempt.is_err_and(|error| error.downcast_ref::<WatchMutationRefused>().is_some()),);
        assert!(!repo_symbol_names(&store, &uid).contains("delta"));
        assert!(code_debt(&db_path).is_empty());
    }

    /// nw-664 review: unindexable memory is keyed by NANOSECOND mtime and
    /// size, so a fixed file restored with the same whole second and size
    /// (`rsync -a`, `tar x`) is retried rather than ignored.
    #[test]
    fn code_startup_retries_a_fixed_source_restored_within_the_same_second() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let broken = root.join("src/broken.js");
        let broken_body = "}}} ((( @@@ %%% ;;\n";
        std::fs::write(&broken, broken_body).unwrap();
        assert!(code_startup_batches(&db_path, &root, &store) > 0);
        let recorded = std::fs::metadata(&broken).unwrap().modified().unwrap();
        let since_epoch = recorded.duration_since(std::time::UNIX_EPOCH).unwrap();
        let same_second = std::time::UNIX_EPOCH
            + Duration::from_secs(since_epoch.as_secs())
            + Duration::from_nanos(if since_epoch.subsec_nanos() == 123_456_789 {
                987_654_321
            } else {
                123_456_789
            });
        let mut fixed = String::from("function mended(){}");
        while fixed.len() < broken_body.len() {
            fixed.push(' ');
        }
        assert_eq!(fixed.len(), broken_body.len());
        std::fs::write(&broken, &fixed).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&broken)
            .unwrap()
            .set_modified(same_second)
            .unwrap();
        assert!(code_startup_batches(&db_path, &root, &store) > 0);
        assert!(repo_symbol_names(&store, &uid).contains("mended"));
    }

    /// Run a code watcher on a thread until `stop`; returns once it is ready.
    #[cfg(unix)]
    fn spawn_live_code_watcher(
        watcher: CodeWatcher,
        store: Arc<GraphStore>,
        debounce_ms: u64,
    ) -> (
        ShutdownHandle,
        std::thread::JoinHandle<Result<(), anyhow::Error>>,
    ) {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let watcher = watcher
            .with_debounce_ms(debounce_ms)
            .with_ready_callback(move || {
                let _ = ready_tx.send(());
            });
        let stop = watcher.shutdown_handle();
        let handle = std::thread::spawn(move || watcher.run_with_store(store, None));
        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("code watcher should become ready");
        // Let the filesystem subscription settle before the test edits.
        std::thread::sleep(Duration::from_millis(300));
        (stop, handle)
    }

    #[cfg(unix)]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// nw-664 review: a "could not read" disclosure must not outlive the
    /// problem until the next restart. Once a live batch reads (or deletes)
    /// the path and publishes, `brain status` stops showing it.
    #[cfg(unix)]
    #[test]
    fn a_published_live_batch_clears_a_stale_unreadable_disclosure() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) =
            index_fixture_repo_on_disk(&dir, &[("tools/util.py", "def util():\n    return 1\n")]);
        let util = root.join("tools/util.py");
        std::fs::write(&util, "def util_gap():\n    return 2\n").unwrap();
        std::fs::set_permissions(&util, std::fs::Permissions::from_mode(0o000)).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let (stop, handle) = spawn_live_code_watcher(
            CodeWatcher::new(&db_path, &root, "test"),
            store.clone(),
            100,
        );
        let disclosed = code_debt(&db_path);
        std::fs::set_permissions(&util, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            disclosed
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            vec![util.to_string_lossy().into_owned()],
            "precondition: startup disclosed the unreadable source"
        );

        std::fs::write(&util, "def util_live():\n    return 3\n").unwrap();
        wait_until("the live edit to land", || {
            repo_symbol_names(&store, &uid).contains("util_live")
        });
        wait_until("the stale disclosure to clear", || {
            code_debt(&db_path).is_empty()
        });
        stop.stop();
        handle.join().unwrap().unwrap();
    }

    /// nw-669: the LIVE path dropped a `Skipped` batch after a warning — no
    /// retry, no disclosure. With one unreadable contract-language source in
    /// the repo every live edit was silently lost. A skipped live batch is
    /// now disclosed as owed and retried on the shared backoff until it lands.
    #[cfg(unix)]
    #[test]
    fn a_skipped_live_batch_is_disclosed_and_retried_until_it_lands() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, uid) = index_fixture_repo_on_disk(&dir, &[]);
        let locked = root.join("src/locked.js");
        std::fs::write(&locked, "export function locked() { return 1; }\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let watcher = CodeWatcher::new(&db_path, &root, "test")
            .with_reconcile_retry_base(Duration::from_millis(300));
        let (stop, handle) = spawn_live_code_watcher(watcher, store.clone(), 100);

        let edited = root.join("src/b.js");
        std::fs::write(
            &edited,
            "import { helper } from './a.js';\nexport function alphaLive() { return helper(); }\n",
        )
        .unwrap();
        let edited_key = edited.to_string_lossy().into_owned();
        let owed = || {
            code_debt(&db_path)
                .into_iter()
                .any(|(path, reason)| path == edited_key && reason.contains("retrying"))
        };
        let blocked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_until("the skipped live edit to be disclosed as owed", owed);
            // Checked while the file is still locked, before anything can land.
            assert!(
                !handle.is_finished(),
                "the watcher keeps running while the edit is owed"
            );
            assert!(!repo_symbol_names(&store, &uid).contains("alphaLive"));
        }));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        if let Err(panic) = blocked {
            stop.stop();
            let _ = handle.join();
            std::panic::resume_unwind(panic);
        }

        wait_until("the retried edit to land", || {
            repo_symbol_names(&store, &uid).contains("alphaLive")
        });
        wait_until("the disclosure to clear", || code_debt(&db_path).is_empty());
        stop.stop();
        handle.join().unwrap().unwrap();
    }

    /// nw-669 review counterweight: while a retry is already owed and its
    /// backoff is not due, another skipped live batch must NOT trigger an
    /// extra reconciliation. The owed retry's recomputed drift already covers
    /// the new paths; resetting it to "now" made every autosave in a
    /// permanently blocked repo cost a walk + a failing replay.
    #[cfg(unix)]
    #[test]
    fn a_skipped_live_batch_does_not_hurry_an_owed_retry() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicU32;
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (db_path, root, _uid) = index_fixture_repo_on_disk(&dir, &[]);
        let locked = root.join("src/locked.js");
        std::fs::write(&locked, "export function locked() { return 1; }\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let batches = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&batches);
        let store = Arc::new(GraphStore::open_or_create(&db_path).unwrap());
        let mut watcher = CodeWatcher::new(&db_path, &root, "test")
            .with_reconcile_retry_base(Duration::from_secs(600));
        // Startup prepares before taking a write lease. Count the actual
        // canonical attempts so a pre-lease failure still exercises backoff.
        watcher.contract_plan_observer = Some(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        let (stop, handle) = spawn_live_code_watcher(watcher, store, 100);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let first = root.join("src/b.js");
            std::fs::write(&first, "export function first() { return 1; }\n").unwrap();
            let first_key = first.to_string_lossy().into_owned();
            // One live batch, then the immediate reconciliation's replay:
            // both fail, and a retry is owed ten minutes out.
            wait_until("the first skipped edit to be disclosed as owed", || {
                batches.load(Ordering::SeqCst) >= 2
                    && code_debt(&db_path)
                        .iter()
                        .any(|(path, reason)| path == &first_key && reason.contains("retrying"))
            });
            let owed_once = batches.load(Ordering::SeqCst);
            assert_eq!(owed_once, 2, "one live batch plus one replay");

            std::fs::write(
                root.join("src/c.js"),
                "export function second() { return 2; }\n",
            )
            .unwrap();
            wait_until("the second live batch", || {
                batches.load(Ordering::SeqCst) > owed_once
            });
            std::thread::sleep(Duration::from_millis(1500));
            assert_eq!(
                batches.load(Ordering::SeqCst),
                owed_once + 1,
                "a second skipped batch must not trigger another reconciliation \
                 while one is owed and not yet due"
            );
        }));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        stop.stop();
        let joined = handle.join();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        joined.unwrap().unwrap();
    }
}
