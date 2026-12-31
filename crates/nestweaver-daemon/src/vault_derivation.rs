//! Daemon-owned Markdown link derivation records and admission.
use super::{
    ConnectionGuard, DaemonState, IndexedSearchMutation, establish_search_reconciliation_debt,
    establish_search_reconciliation_debt_after, finish_search_reconciliation_with_proof,
    run_full_vault_refresh_with_bridge_debt, search_rebuild_covers_policy_write,
};
use nestweaver_engine::index_limits::NoteLimits;
use nestweaver_engine::index_md::MarkdownRefreshResult;
use nestweaver_engine::markdown_derivation::{
    self, CoverageIdentity, CoverageScope, DerivationPhase, DerivationRecords, RecordError,
    VaultDerivationRecord, coverage_identity, expectation, filesystem_source, load_records,
    requires_current_derivation, save_records,
};
use nestweaver_schema::Vault;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tonic::Status;

fn note_limits(state: &DaemonState) -> NoteLimits {
    state
        .instance_cfg
        .as_ref()
        .map(|config| config.indexing.note_limits())
        .unwrap_or_default()
}

fn extra_ignore(_state: &DaemonState) -> Vec<String> {
    Vec::new()
}

fn cancelled(state: &DaemonState) -> bool {
    state.shutdown_started.load(Ordering::SeqCst)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WatchedRoot {
    registration_id: u64,
    identity: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
enum DerivationRoot {
    Explicit,
    Background(Option<WatchedRoot>),
}

fn watched_root(state: &DaemonState, path: &Path) -> anyhow::Result<Option<WatchedRoot>> {
    let slot = state
        .watcher_stop
        .lock()
        .map_err(|_| anyhow::anyhow!("vault watcher registration lock poisoned"))?;
    Ok(slot.as_ref().and_then(|registration| {
        let root = registration
            .vault_root
            .as_ref()
            .filter(|root| root.path.as_path() == path)?;
        Some(WatchedRoot {
            registration_id: registration.id,
            identity: root.identity,
        })
    }))
}

fn require_background_root(
    state: &DaemonState,
    path: &Path,
    expected: Option<WatchedRoot>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        watched_root(state, path)? == expected
            && expected.is_none_or(|root| {
                (!cfg!(unix) || root.identity.is_some())
                    && nestweaver_engine::watcher::matches_vault_watch_root(path, root.identity)
            }),
        "vault {path:?} changed from its admitted watcher root; waiting for the original directory"
    );
    Ok(())
}

/// A direct rename away and back can restore the admitted inode. Its
/// change time still invalidates an inventory prepared across that interval.
#[cfg(unix)]
fn watched_root_change_time(
    path: &Path,
    watched: Option<WatchedRoot>,
) -> anyhow::Result<Option<(i64, i64)>> {
    use std::os::unix::fs::MetadataExt;

    if watched.is_none() {
        return Ok(None);
    }
    let meta = std::fs::symlink_metadata(path)?;
    Ok(Some((meta.ctime(), meta.ctime_nsec())))
}

#[cfg(not(unix))]
fn watched_root_change_time(
    _path: &Path,
    _watched: Option<WatchedRoot>,
) -> anyhow::Result<Option<(i64, i64)>> {
    Ok(None)
}

/// The data instance derivation records are stamped and validated with.
///
/// nw-693: the LIVE identity, never the boot snapshot. A config-less daemon
/// that booted before the database recorded its instance snapshotted
/// `"default"` and stamped records with it; after a restart it adopted the
/// recorded instance and every record read as `ForeignRecord`.
fn record_instance(state: &DaemonState) -> String {
    state.effective_data_instance_id()
}

/// nw-693: heal records a config-less daemon stamped with the ambient
/// `"default"` before the database recorded its instance. Called only on the
/// WRITER paths (every stamp, demotion and migration, which a refresh runs
/// through), never from a read, because it rewrites the sidecar. Only toward
/// the instance the DATABASE carries; a `--config`-stated instance is intent
/// and is never rebound.
fn heal_ambient_default(
    state: &DaemonState,
    identity: &nestweaver_store::PublicationIdentity,
) -> Result<(), RecordError> {
    if state.instance_stated_by_config {
        return Ok(());
    }
    // The database's own instance: its record, else the single instance its
    // repos and vaults carry (`effective_data_instance_id`'s precedence).
    let recorded = record_instance(state);
    if markdown_derivation::rebind_ambient_default_records(&state.db_path, identity, &recorded)? {
        tracing::info!(
            instance = %recorded,
            "re-bound Markdown derivation records stamped with the ambient default instance"
        );
    }
    Ok(())
}

fn load_or_empty(
    state: &DaemonState,
    identity: &nestweaver_store::PublicationIdentity,
) -> Result<DerivationRecords, RecordError> {
    let instance = record_instance(state);
    let expected = expectation(identity, &instance);
    Ok(load_records(&state.db_path, &expected)?.unwrap_or_default())
}

fn persist(
    state: &DaemonState,
    identity: &nestweaver_store::PublicationIdentity,
    records: &DerivationRecords,
) -> Result<(), RecordError> {
    let instance = record_instance(state);
    save_records(&state.db_path, records, &expectation(identity, &instance))
}

/// Reuse the recorded coverage scope so IndexVault's FullRegisteredPolicy is
/// not remigrated as LegacyIndexedInventory, and a completed legacy migration
/// is not treated as SourceChanged by a Full-default admit.
fn coverage_for_vault(
    vault: &Vault,
    source: &markdown_derivation::SourceIdentity,
    extra: &[String],
    max_note_bytes: u64,
    records: Option<&DerivationRecords>,
    default_scope: CoverageScope,
) -> Result<CoverageIdentity, RecordError> {
    let scope = records
        .and_then(|records| records.vaults.get(&vault.uid))
        .map(|record| record.coverage.scope.clone())
        .unwrap_or(default_scope);
    let recorded_extra = records
        .and_then(|records| records.vaults.get(&vault.uid))
        .map(|record| record.coverage.extra_ignore_patterns.as_slice());
    let extra = if extra.is_empty() {
        recorded_extra.unwrap_or(extra)
    } else {
        extra
    };
    coverage_identity(
        Path::new(&source.canonical_root),
        extra,
        max_note_bytes,
        scope,
    )
}

fn lookup_vault(state: &DaemonState, vault_path: &Path) -> anyhow::Result<Vault> {
    let canonical = vault_path.canonicalize()?;
    let vaults = state.store.list_vaults(None)?;
    vaults
        .into_iter()
        .find(|vault| {
            Path::new(&vault.root_path).canonicalize().ok().as_deref() == Some(canonical.as_path())
                || Path::new(&vault.root_path) == canonical.as_path()
        })
        .ok_or_else(|| anyhow::anyhow!("indexed vault is not present in the graph"))
}

/// The vault derivation this daemon is running right now, keyed by database
/// path so in-process test daemons over different databases stay apart.
///
/// `brain status` reads it without the write gate, so a derivation (which
/// holds that gate for its whole run) is disclosed while it runs instead of
/// status having nothing to say about the one thing the daemon is doing.
#[derive(Clone, Debug)]
struct DerivationInProgress {
    vault_uid: String,
    root_path: String,
    phase: &'static str,
    started_at_unix_seconds: u64,
    /// Notes the graph held for the vault when the run started; `None` when
    /// the count could not be read.
    indexed_notes: Option<usize>,
}

static IN_PROGRESS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, DerivationInProgress>>,
> = std::sync::LazyLock::new(Default::default);

/// Clears the in-progress entry when the run ends, however it ends.
struct InProgressGuard {
    db_path: std::path::PathBuf,
}

impl InProgressGuard {
    fn begin(state: &DaemonState, vault: &Vault) -> Self {
        let entry = DerivationInProgress {
            vault_uid: vault.uid.clone(),
            root_path: vault.root_path.clone(),
            phase: "recording",
            started_at_unix_seconds: now_unix_seconds(),
            indexed_notes: state.store.count_notes_in_vault(&vault.uid).ok(),
        };
        IN_PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(state.db_path.clone(), entry);
        Self {
            db_path: state.db_path.clone(),
        }
    }

    fn phase(&self, phase: &'static str) {
        if let Some(entry) = IN_PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&self.db_path)
        {
            entry.phase = phase;
        }
        #[cfg(test)]
        tests::observe_phase(&self.db_path, phase);
    }
}

impl Drop for InProgressGuard {
    fn drop(&mut self) {
        IN_PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.db_path);
    }
}

/// The `vault_derivation.in_progress` object, or null when nothing runs.
pub(super) fn in_progress_json(state: &DaemonState) -> serde_json::Value {
    let entry = IN_PROGRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&state.db_path)
        .cloned();
    match entry {
        Some(entry) => serde_json::json!({
            "vault_uid": entry.vault_uid,
            "root_path": entry.root_path,
            "phase": entry.phase,
            "started_at_unix_seconds": entry.started_at_unix_seconds,
            "elapsed_seconds": now_unix_seconds().saturating_sub(entry.started_at_unix_seconds),
            "indexed_notes": entry.indexed_notes,
        }),
        None => serde_json::Value::Null,
    }
}

const BLOCKED_RETRY_BASE_SECS: u64 = 30;
const BLOCKED_RETRY_MAX_SECS: u64 = 60 * 60;

fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Every retry of a Blocked vault is a full derivation refresh under the
/// writer, so the schedule doubles per consecutive failure up to an hour.
fn blocked_retry_delay(attempts: u32) -> u64 {
    let doublings = attempts.saturating_sub(1).min(16);
    BLOCKED_RETRY_BASE_SECS
        .saturating_mul(1 << doublings)
        .min(BLOCKED_RETRY_MAX_SECS)
}

fn blocked_retry_due(records: Option<&DerivationRecords>, vault_uid: &str) -> bool {
    records
        .and_then(|records| records.vaults.get(vault_uid))
        .is_some_and(|record| markdown_derivation::blocked_retry_due(record, now_unix_seconds()))
}

fn block_record(record: &mut VaultDerivationRecord, reason: markdown_derivation::BlockedReason) {
    block_record_at(record, reason, now_unix_seconds());
}

fn block_record_at(
    record: &mut VaultDerivationRecord,
    reason: markdown_derivation::BlockedReason,
    now_unix_seconds: u64,
) {
    record.phase = DerivationPhase::Blocked;
    record.last_error = Some(reason);
    record.attempts = record.attempts.saturating_add(1);
    record.retry_after_unix_seconds =
        Some(now_unix_seconds.saturating_add(blocked_retry_delay(record.attempts)));
    record.witness = None;
    record.pending_generation = None;
    record.completed_generation = None;
}

fn stamp_from_refresh(
    state: &DaemonState,
    vault: &Vault,
    extra: &[String],
    max_note_bytes: u64,
    scope: CoverageScope,
    result: &MarkdownRefreshResult,
    expected_coverage: Option<&CoverageIdentity>,
) -> anyhow::Result<()> {
    if result
        .index
        .skipped
        .iter()
        .any(markdown_derivation::is_coverage_gap)
        || result.publication.disposition
            != nestweaver_engine::manifest::GraphMutationPublicationDisposition::CommittedComplete
    {
        anyhow::bail!("vault derivation requires complete publication coverage");
    }
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    let source = filesystem_source(Path::new(&vault.root_path))?;
    let coverage = coverage_identity(
        Path::new(&source.canonical_root),
        extra,
        max_note_bytes,
        scope,
    )?;
    if let Some(expected) = expected_coverage {
        anyhow::ensure!(
            &coverage == expected,
            "vault ignore policy changed before derivation stamping"
        );
    }
    let notes = state.store.list_notes(Some(&vault.uid))?;
    heal_ambient_default(state, &identity)?;
    let mut records = load_or_empty(state, &identity)?;
    markdown_derivation::record_full_refresh(
        &mut records,
        vault,
        source,
        coverage,
        result,
        &notes,
        &identity,
    )?;
    persist(state, &identity, &records)?;
    Ok(())
}

/// What IndexVault's derivation stamp did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexStamp {
    /// Derivation is Current.
    Current,
    /// The refresh disclosed a coverage GAP (a failure skip: an unreadable
    /// directory or note, a parse error), so the record was persisted Blocked
    /// instead of Current. The graph and its skip rows are committed.
    WithheldForCoverageGap,
}

/// Stamp IndexVault's derivation, or withhold it over a coverage gap.
///
/// nw-651 (DECISION 2026-09-24): a failure skip is DISCLOSED, not a hard
/// failure — IndexVault completes with degraded coverage — and derivation must
/// not read Current while it exists. Refusing by returning an error (the
/// pre-nw-651 shape) failed the whole RPC AND left whatever record was there
/// before untouched: a vault stamped Current yesterday stayed Current over
/// today's unreadable subdirectory. The record is therefore written Blocked
/// (`PublicationIncomplete`), so `brain status` counts it, gated tools refuse,
/// and the background loop retries it on the Blocked backoff — its strict walk
/// fails closed until the directory is readable, then stamps Current.
///
/// What the graph holds meanwhile: every route RETAINS already-indexed notes
/// under an unreadable directory (the full index hands off to the `--since`
/// route rather than replacing the vault). They are kept but not refreshed,
/// and their links into rewritten notes may be stale — which is precisely what
/// "not Current" tells the link-graph tools.
pub(super) fn stamp_index_success(
    state: &DaemonState,
    vault_path: &Path,
    extra: &[String],
    max_note_bytes: u64,
    result: &MarkdownRefreshResult,
) -> anyhow::Result<IndexStamp> {
    if withhold_if_coverage_gap(
        state,
        vault_path,
        extra,
        max_note_bytes,
        &result.index.skipped,
    )? {
        return Ok(IndexStamp::WithheldForCoverageGap);
    }
    let vault = lookup_vault(state, vault_path)?;
    stamp_from_refresh(
        state,
        &vault,
        extra,
        max_note_bytes,
        CoverageScope::FullRegisteredPolicy,
        result,
        None,
    )?;
    Ok(IndexStamp::Current)
}

/// Persist the vault's derivation Blocked when `skipped` holds a coverage
/// GAP; `Ok(true)` when it did. ONE rule for every daemon route that commits
/// vault content without stamping it: IndexVault (via
/// [`stamp_index_success`]) and RefreshVaultSince.
///
/// nw-651: RefreshVaultSince admits a Current vault through `ensure_current`
/// and never touched the record afterwards, so a watcher- or RPC-driven
/// refresh that disclosed an unreadable directory left the vault Current —
/// contradicting the decision that derivation must not read Current while
/// such a row exists. A refresh never STAMPS Current, so this only ever
/// demotes; a clean refresh leaves the record exactly as it was.
pub(super) fn withhold_if_coverage_gap(
    state: &DaemonState,
    vault_path: &Path,
    extra: &[String],
    max_note_bytes: u64,
    skipped: &[nestweaver_parser::SkippedFile],
) -> anyhow::Result<bool> {
    if !skipped.iter().any(markdown_derivation::is_coverage_gap) {
        return Ok(false);
    }
    let vault = lookup_vault(state, vault_path)?;
    withhold_for_coverage_gap(state, &vault, extra, max_note_bytes)?;
    Ok(true)
}

fn withhold_for_coverage_gap(
    state: &DaemonState,
    vault: &Vault,
    extra: &[String],
    max_note_bytes: u64,
) -> anyhow::Result<()> {
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    let source = filesystem_source(Path::new(&vault.root_path))?;
    let coverage = coverage_identity(
        Path::new(&source.canonical_root),
        extra,
        max_note_bytes,
        CoverageScope::FullRegisteredPolicy,
    )?;
    heal_ambient_default(state, &identity)?;
    let mut records = load_or_empty(state, &identity)?;
    let mut record = records
        .vaults
        .remove(&vault.uid)
        .unwrap_or_else(|| VaultDerivationRecord::pending(vault, source.clone(), coverage.clone()));
    record.source = source;
    record.coverage = coverage;
    record.derivation_version = markdown_derivation::DERIVATION_VERSION;
    block_record(
        &mut record,
        markdown_derivation::BlockedReason::PublicationIncomplete,
    );
    records.vaults.insert(vault.uid.clone(), record);
    persist(state, &identity, &records)?;
    Ok(())
}

fn migrate_vault(
    state: &DaemonState,
    vault: &Vault,
    extra: &[String],
    max_note_bytes: u64,
    default_scope: CoverageScope,
    gate_held: bool,
    derivation_root: DerivationRoot,
) -> anyhow::Result<()> {
    let root = Path::new(&vault.root_path);
    let check_background_root = || {
        if let DerivationRoot::Background(expected) = derivation_root {
            require_background_root(state, root, expected)?;
        }
        Ok::<_, anyhow::Error>(())
    };
    check_background_root()?;
    if cancelled(state) {
        anyhow::bail!("vault derivation cancelled");
    }
    let progress = InProgressGuard::begin(state, vault);
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    let source = filesystem_source(Path::new(&vault.root_path))?;
    if nestweaver_schema::vault_uid(&vault.instance_id, &source.canonical_root) != vault.uid {
        anyhow::bail!("vault source identity does not match its UID");
    }
    heal_ambient_default(state, &identity)?;
    let mut records = load_or_empty(state, &identity)?;
    let coverage = coverage_for_vault(
        vault,
        &source,
        extra,
        max_note_bytes,
        Some(&records),
        default_scope,
    )?;
    let mut record = records
        .vaults
        .remove(&vault.uid)
        .unwrap_or_else(|| VaultDerivationRecord::pending(vault, source.clone(), coverage.clone()));
    record.source = source.clone();
    record.coverage = coverage.clone();
    // This attempt targets the current version. Keeping the old one would
    // let OlderVersion (retryable, checked before the phase) bypass the
    // Blocked backoff if the attempt fails.
    record.derivation_version = markdown_derivation::DERIVATION_VERSION;
    record.phase = DerivationPhase::Pending;
    record.witness = None;
    record.pending_generation = None;
    record.completed_generation = None;
    records.vaults.insert(vault.uid.clone(), record.clone());
    persist(state, &identity, &records)?;

    progress.phase("refreshing notes");
    let admission = establish_search_reconciliation_debt(state, "vault_derivation")?;
    let reader = nestweaver_engine::index_md::filesystem_vault_reader(
        Path::new(&source.canonical_root),
        note_limits(state),
    )
    .strict_enumeration();
    let refresh = run_full_vault_refresh_with_bridge_debt(
        state,
        &format!("Markdown derivation of vault {}", vault.root_path),
        || {
            nestweaver_engine::index_md::refresh_indexed_markdown_derivation(
                &reader,
                &state.store,
                vault,
                || cancelled(state) || check_background_root().is_err(),
            )
        },
    );
    let result = match refresh {
        Ok(result) => result,
        Err(error) => {
            let mut records = load_or_empty(state, &identity)?;
            if let Some(record) = records.vaults.get_mut(&vault.uid) {
                block_record(
                    record,
                    markdown_derivation::BlockedReason::SourceUnavailable,
                );
            }
            persist(state, &identity, &records)?;
            return Err(error);
        }
    };
    check_background_root()?;
    progress.phase("reconciling search");
    let mutation = IndexedSearchMutation::Unknown;
    finish_search_reconciliation_with_proof(
        state,
        mutation,
        "vault_derivation",
        admission,
        gate_held,
    )?;
    progress.phase("stamping");
    if let Err(error) = stamp_from_refresh(
        state,
        vault,
        &coverage.extra_ignore_patterns,
        max_note_bytes,
        coverage.scope.clone(),
        &result,
        Some(&coverage),
    ) {
        // Left Pending, the record would be admitted as retryable again at
        // once and the background loop would rerun a full refresh every few
        // seconds. Blocked retries on the backoff schedule instead.
        let mut records = load_or_empty(state, &identity)?;
        if let Some(record) = records.vaults.get_mut(&vault.uid) {
            block_record(
                record,
                markdown_derivation::BlockedReason::PublicationIncomplete,
            );
        }
        persist(state, &identity, &records)?;
        return Err(error);
    }
    Ok(())
}

/// A full-policy record is also the durable retry mode: after a failed policy
/// reconciliation its new digest already matches disk, but the inventory debt
/// must not fall back to the legacy, indexed-path-only migration.
fn policy_reconciliation_needed(
    record: Option<&VaultDerivationRecord>,
    coverage: &CoverageIdentity,
) -> bool {
    record.is_some_and(|record| {
        record.coverage.policy_digest != coverage.policy_digest
            || (record.coverage.scope == CoverageScope::FullRegisteredPolicy
                && record.phase != DerivationPhase::Current)
    })
}

fn reconcile_policy_named(
    state: &DaemonState,
    vault_uid: &str,
    expected: Option<WatchedRoot>,
) -> anyhow::Result<()> {
    let (vault, coverage, mut admission, root_change_time) = {
        let _gate = state.write_gate.blocking_lock("vault_policy_prepare");
        anyhow::ensure!(!cancelled(state), "vault policy reconciliation cancelled");
        let vault = state.store.lookup_vault(vault_uid)?;
        let root = Path::new(&vault.root_path);
        require_background_root(state, root, expected)?;
        let root_change_time = watched_root_change_time(root, expected)?;
        let identity = state
            .store
            .publication_identity()?
            .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
        let source = filesystem_source(Path::new(&vault.root_path))?;
        anyhow::ensure!(
            nestweaver_schema::vault_uid(&vault.instance_id, &source.canonical_root) == vault.uid,
            "vault source identity does not match its UID"
        );
        let mut records = load_or_empty(state, &identity)?;
        let mut coverage = coverage_for_vault(
            &vault,
            &source,
            &extra_ignore(state),
            note_limits(state).max_note_bytes(),
            Some(&records),
            CoverageScope::FullRegisteredPolicy,
        )?;
        if markdown_derivation::admit_vault(
            Some(&records),
            &expectation(&identity, &record_instance(state)),
            &vault,
            &source,
            &coverage,
            false,
        )
        .is_ok()
        {
            return Ok(());
        }
        coverage.scope = CoverageScope::FullRegisteredPolicy;
        let mut record = records.vaults.remove(vault_uid).unwrap_or_else(|| {
            VaultDerivationRecord::pending(&vault, source.clone(), coverage.clone())
        });
        record.source = source;
        record.coverage = coverage.clone();
        record.derivation_version = markdown_derivation::DERIVATION_VERSION;
        record.phase = DerivationPhase::Pending;
        record.witness = None;
        record.pending_generation = None;
        record.completed_generation = None;
        records.vaults.insert(vault.uid.clone(), record);
        persist(state, &identity, &records)?;
        let admission = establish_search_reconciliation_debt(state, "vault_policy")?;
        (vault, coverage, admission, root_change_time)
    };
    let progress = InProgressGuard::begin(state, &vault);
    progress.phase("reconciling ignore policy");
    let reader = nestweaver_engine::index_md::filesystem_vault_reader(
        Path::new(&vault.root_path),
        note_limits(state),
    )
    .strict_enumeration();
    let result = run_full_vault_refresh_with_bridge_debt(
        state,
        &format!("ignore policy refresh of vault {}", vault.root_path),
        || {
            nestweaver_engine::index_md::refresh_registered_markdown_policy(
                &reader,
                &state.store,
                &vault,
                &coverage.extra_ignore_patterns,
                || {
                    let gate = state.write_gate.blocking_lock("vault_policy_write");
                    anyhow::ensure!(!cancelled(state), "vault policy reconciliation cancelled");
                    #[cfg(test)]
                    tests::observe_phase(&state.db_path, "policy write admission");
                    let root = Path::new(&vault.root_path);
                    require_background_root(state, root, expected)?;
                    anyhow::ensure!(
                        watched_root_change_time(root, expected)? == root_change_time,
                        "vault root changed during policy inventory; retrying"
                    );
                    // A remove admitted during the off-gate scan must stay removed.
                    state.store.lookup_vault(&vault.uid)?;
                    // Search recovery can consume preflight debt while this scan
                    // is off-gate. Re-establish debt on every actual write
                    // admission, including reacquisition after publication yield.
                    admission = establish_search_reconciliation_debt_after(
                        state,
                        "vault_policy",
                        Some(admission),
                    )?;
                    Ok(gate)
                },
            )
        },
    );
    #[cfg(test)]
    tests::observe_phase(&state.db_path, "policy refresh returned");
    let _gate = state.write_gate.blocking_lock("vault_policy_postflight");
    let finish = (|| {
        let result = result?;
        require_background_root(state, Path::new(&vault.root_path), expected)?;
        anyhow::ensure!(
            coverage
                == coverage_identity(
                    Path::new(&vault.root_path),
                    &coverage.extra_ignore_patterns,
                    note_limits(state).max_note_bytes(),
                    CoverageScope::FullRegisteredPolicy,
                )?,
            "vault ignore policy changed before derivation stamping"
        );
        anyhow::ensure!(!cancelled(state), "vault policy reconciliation cancelled");
        if search_rebuild_covers_policy_write(state, admission, &result.publication) {
            tracing::info!(
                generation = result.publication.generation_after,
                "a full search rebuild already covers the committed vault policy"
            );
        } else {
            finish_search_reconciliation_with_proof(
                state,
                IndexedSearchMutation::Unknown,
                "vault_policy",
                admission,
                true,
            )?;
        }
        stamp_from_refresh(
            state,
            &vault,
            &coverage.extra_ignore_patterns,
            note_limits(state).max_note_bytes(),
            CoverageScope::FullRegisteredPolicy,
            &result,
            Some(&coverage),
        )
    })();
    if finish.is_err() {
        let identity = state
            .store
            .publication_identity()?
            .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
        let mut records = load_or_empty(state, &identity)?;
        if let Some(record) = records.vaults.get_mut(&vault.uid) {
            block_record(
                record,
                markdown_derivation::BlockedReason::SourceUnavailable,
            );
        }
        persist(state, &identity, &records)?;
    }
    finish
}

pub(super) fn ensure_current(
    state: &DaemonState,
    vault_path: &Path,
    extra: &[String],
    max_note_bytes: u64,
) -> anyhow::Result<()> {
    if state.read_only {
        anyhow::bail!("read-only replica cannot migrate vault derivation");
    }
    let vault = lookup_vault(state, vault_path)?;
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    let source = filesystem_source(Path::new(&vault.root_path))?;
    heal_ambient_default(state, &identity)?;
    let instance = record_instance(state);
    let records = load_records(&state.db_path, &expectation(&identity, &instance))?;
    let coverage = coverage_for_vault(
        &vault,
        &source,
        extra,
        max_note_bytes,
        records.as_ref(),
        CoverageScope::FullRegisteredPolicy,
    )?;
    anyhow::ensure!(
        !records
            .as_ref()
            .and_then(|records| records.vaults.get(&vault.uid))
            .is_some_and(|record| record.coverage.policy_digest != coverage.policy_digest),
        "vault ignore policy requires automatic full inventory reconciliation; retry after it completes"
    );
    match markdown_derivation::admit_vault(
        records.as_ref(),
        &expectation(&identity, &instance),
        &vault,
        &source,
        &coverage,
        false,
    ) {
        Ok(()) => Ok(()),
        Err(error) if error.retryable || blocked_retry_due(records.as_ref(), &vault.uid) => {
            migrate_vault(
                state,
                &vault,
                extra,
                max_note_bytes,
                CoverageScope::FullRegisteredPolicy,
                false,
                DerivationRoot::Explicit,
            )
        }
        Err(error) => {
            let blocked = records
                .as_ref()
                .and_then(|records| records.vaults.get(&vault.uid))
                .filter(|record| record.phase == DerivationPhase::Blocked);
            match blocked {
                // The vault-specific remedy replaces the generic path-free
                // one in `DerivationUnavailable`'s Display, so it is said once.
                Some(record) => Err(anyhow::anyhow!(
                    "Markdown link derivation is not current ({:?}): {}",
                    error.reason,
                    blocked_vault_remedy(state, &vault, record, now_unix_seconds())
                )),
                None => Err(error.into()),
            }
        }
    }
}

/// nw-694: what a refusal over a Blocked vault must say. The bare
/// "Markdown link derivation is not current (SourceBlocked)" named neither the
/// directory nor the way out, and the refusal repeats until the backoff
/// expires even after the directory is fixed. It now names the vault, the
/// directories that cannot be read NOW (one non-strict walk, only on this
/// refusal path), when the automatic retry is due, and the remedy: a FULL
/// refresh re-derives the vault at once, because IndexVault does not wait on
/// the Blocked backoff.
fn blocked_vault_remedy(
    state: &DaemonState,
    vault: &Vault,
    record: &VaultDerivationRecord,
    now_unix_seconds: u64,
) -> String {
    use nestweaver_engine::content_reader::{ContentReader, UNREADABLE_DIR_REASON};
    let reader = nestweaver_engine::index_md::filesystem_vault_reader(
        Path::new(&vault.root_path),
        note_limits(state),
    );
    let unreadable: Vec<String> = match reader.list_files() {
        Ok(_) => reader
            .skipped_dirs()
            .into_iter()
            .filter(|dir| dir.reason == UNREADABLE_DIR_REASON)
            .map(|dir| dir.path)
            .collect(),
        Err(error) => vec![format!("the vault root itself ({error})")],
    };
    let blocked_on = if unreadable.is_empty() {
        "no directory is unreadable now".to_string()
    } else {
        format!("unreadable now: {}", unreadable.join(", "))
    };
    let retry = match record.retry_after_unix_seconds {
        Some(at) if at > now_unix_seconds => format!(
            "the automatic retry is due in {}s (unix time {at})",
            at - now_unix_seconds
        ),
        _ => "the automatic retry is due now".to_string(),
    };
    format!(
        "vault {} is blocked ({:?}; {blocked_on}); {retry}. To re-derive it now, fix the \
         directory and run a full `nestweaver brain refresh {}` (without --since)",
        vault.root_path,
        record
            .last_error
            .unwrap_or(markdown_derivation::BlockedReason::SourceUnavailable),
        vault.root_path,
    )
}

pub(super) fn admit_tool(state: &DaemonState, tool: &str) -> Result<(), Status> {
    if !requires_current_derivation(tool) {
        return Ok(());
    }
    // In-memory test graphs use a non-durable db_path marker and have no
    // derivation sidecar. Fail-closing those RPCs would mask authorization
    // refusals with RecordUnavailable.
    if state.db_path == Path::new(":memory:") {
        return Ok(());
    }
    markdown_derivation::admit_all_vaults_with_snapshot(
        &state.store,
        &state.db_path,
        &record_instance(state),
        &extra_ignore(state),
        note_limits(state).max_note_bytes(),
        state.read_only,
        state.snapshot_derivation.as_deref(),
    )
    .map_err(|error| Status::failed_precondition(error.to_string()))
}

/// nw-1066: reconcile the graph-derived `vault_refresh_required` rows with
/// what this daemon is doing about them. Only the vault whose derivation is
/// running right now (the live `in_progress` entry) is marked `re_deriving`
/// (additive; the row and remedy stay) with the progress the daemon knows.
/// Every other vault keeps the actionable row: a Pending/Running record with
/// no live entry may be stuck (an unreadable root, an interrupted run), so it
/// gains a `queued` mark and a hint instead of being suppressed. A Blocked
/// vault, a vault without a record, and every vault of a read-only daemon
/// keep the plain actionable row.
pub(super) fn reconcile_vault_refresh_rows(
    value: &mut serde_json::Value,
    in_progress: &serde_json::Value,
    phase_of: impl Fn(&str) -> Option<DerivationPhase>,
    read_only: bool,
) {
    let compatibility = if value.get("index_compatibility").is_some() {
        value.get_mut("index_compatibility")
    } else {
        value.pointer_mut("/_meta/index_compatibility")
    };
    let Some(rows) = compatibility
        .and_then(|compatibility| compatibility.get_mut("vault_refresh_required"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let active_uid = in_progress.get("vault_uid").and_then(|uid| uid.as_str());
    for row in rows {
        let Some(uid) = row.get("vault_uid").and_then(|uid| uid.as_str()) else {
            continue;
        };
        let uid = uid.to_string();
        let Some(object) = row.as_object_mut() else {
            continue;
        };
        if active_uid == Some(uid.as_str()) {
            object.insert("re_deriving".to_string(), serde_json::json!(true));
            for key in ["phase", "elapsed_seconds", "indexed_notes"] {
                if let Some(progress) = in_progress.get(key) {
                    object.insert(key.to_string(), progress.clone());
                }
            }
        } else if !read_only
            && matches!(
                phase_of(&uid),
                Some(DerivationPhase::Pending | DerivationPhase::Running)
            )
        {
            object.insert("queued".to_string(), serde_json::json!(true));
            object.insert(
                "hint".to_string(),
                serde_json::json!(
                    "the daemon normally re-derives this after an upgrade; if it does not clear, run a full refresh"
                ),
            );
        }
    }
}

pub(super) fn status_overlay(state: &DaemonState, value: &mut serde_json::Value) {
    let identity = match state.store.publication_identity() {
        Ok(Some(identity)) => identity,
        _ => return,
    };
    let instance = record_instance(state);
    let loaded = load_records(&state.db_path, &expectation(&identity, &instance));
    // A foreign record set used to be swallowed here, so `brain status`
    // looked healthy while every link-graph read refused with ForeignRecord.
    if matches!(loaded, Err(RecordError::ForeignIdentity))
        && let serde_json::Value::Object(object) = value
    {
        object.insert(
            "vault_derivation".to_string(),
            serde_json::json!({
                "expected_version": markdown_derivation::DERIVATION_VERSION,
                "foreign_records": {
                    "daemon_instance": instance,
                    "instance_stated_by_config": state.instance_stated_by_config,
                },
                "read_only": state.read_only,
            }),
        );
        let degraded = object
            .entry("degraded_components")
            .or_insert_with(|| serde_json::json!([]));
        if let Some(components) = degraded.as_array_mut()
            && !components
                .iter()
                .any(|component| component.as_str() == Some("vault_derivation"))
        {
            components.push(serde_json::json!("vault_derivation"));
        }
        return;
    }
    let records = loaded.ok().flatten();
    let in_progress = in_progress_json(state);
    // A derivation that runs before any record exists (the sidecar was lost)
    // is still disclosed.
    let Some(records) =
        records.or_else(|| (!in_progress.is_null()).then(DerivationRecords::default))
    else {
        return;
    };
    reconcile_vault_refresh_rows(
        value,
        &in_progress,
        |uid| records.vaults.get(uid).map(|record| record.phase),
        state.read_only,
    );
    let pending = records
        .vaults
        .values()
        .filter(|record| record.phase != DerivationPhase::Current)
        .count()
        .max(usize::from(!in_progress.is_null()));
    // nw-694: name the Blocked vaults, so the text render can say a vault is
    // blocked rather than leaving it to a JSON-only count.
    let blocked: Vec<serde_json::Value> = records
        .vaults
        .values()
        .filter(|record| record.phase == DerivationPhase::Blocked)
        .map(|record| {
            serde_json::json!({
                "vault_uid": record.vault_uid,
                "root_path": record.source.canonical_root,
                "reason": record.last_error,
                "retry_after_unix_seconds": record.retry_after_unix_seconds,
            })
        })
        .collect();
    let initial_add_required: Vec<_> = if let Some(vaults) = value
        .get("vaults")
        .and_then(serde_json::Value::as_array)
        .filter(|_| !state.read_only)
    {
        let registered = vaults
            .iter()
            .filter_map(|vault| vault.get("uid").and_then(serde_json::Value::as_str))
            .collect::<std::collections::HashSet<_>>();
        let active_uid = in_progress
            .get("vault_uid")
            .and_then(serde_json::Value::as_str);
        records
            .vaults
            .values()
            .filter(|record| {
                record.phase != DerivationPhase::Current
                    && active_uid != Some(record.vault_uid.as_str())
                    && !registered.contains(record.vault_uid.as_str())
            })
            .map(|record| {
                serde_json::json!({
                    "vault_uid": record.vault_uid,
                    "root_path": record.source.canonical_root,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    if let serde_json::Value::Object(object) = value {
        object.insert(
            "vault_derivation".to_string(),
            serde_json::json!({
                "expected_version": markdown_derivation::DERIVATION_VERSION,
                "pending_or_blocked_vaults": pending,
                "blocked_vaults": blocked,
                "initial_add_required": initial_add_required,
                "in_progress": in_progress,
                "read_only": state.read_only,
            }),
        );
    }
}

pub(super) async fn run(state: Arc<DaemonState>) {
    if state.read_only {
        return;
    }
    let mut shutdown = state.shutdown_tx.subscribe();
    let mut delay = 0u64;
    loop {
        if state.shutdown_started.load(Ordering::SeqCst) || *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(delay)) => {},
        }
        if state.shutdown_started.load(Ordering::SeqCst) {
            break;
        }
        let inspect = Arc::clone(&state);
        let next = tokio::task::spawn_blocking(move || inspect_next(&inspect)).await;
        let Some(vault_uid) = next.ok().and_then(|result| result.ok()).flatten() else {
            delay = 2;
            continue;
        };
        let guard = match ConnectionGuard::background_write(&state) {
            Ok(guard) => guard,
            Err(_) => break,
        };
        let work = Arc::clone(&state);
        let result = tokio::task::spawn_blocking(move || {
            let _connection_guard = guard;
            migrate_background(&work, &vault_uid)
        })
        .await;
        delay = match result {
            Ok(Ok(())) => 0,
            _ => 4,
        };
    }
}

pub(super) fn inspect_next(state: &DaemonState) -> anyhow::Result<Option<String>> {
    let identity = match state.store.publication_identity()? {
        Some(identity) => identity,
        None => return Ok(None),
    };
    // nw-693 review (M1): a sidecar an older daemon stamped with the ambient
    // "default" failed this load with ForeignIdentity, which the loop dropped
    // and retried every 2s forever. It is due: `migrate_named` heals it under
    // the write lease, so an upgrade heals without a manual refresh.
    if !state.instance_stated_by_config
        && markdown_derivation::records_await_ambient_rebind(
            &state.db_path,
            &identity,
            &record_instance(state),
        )
    {
        return Ok(state
            .store
            .list_vaults(None)?
            .into_iter()
            .find(|vault| eligible_background_root(state, vault))
            .map(|vault| vault.uid));
    }
    let records = load_or_empty(state, &identity)?;
    let extra = extra_ignore(state);
    let max_note_bytes = note_limits(state).max_note_bytes();
    for vault in state.store.list_vaults(None)? {
        if !eligible_background_root(state, &vault) {
            continue;
        }
        let Ok(source) = filesystem_source(Path::new(&vault.root_path)) else {
            continue;
        };
        let Ok(coverage) = coverage_for_vault(
            &vault,
            &source,
            &extra,
            max_note_bytes,
            Some(&records),
            CoverageScope::LegacyIndexedInventory,
        ) else {
            continue;
        };
        if markdown_derivation::admit_vault(
            Some(&records),
            &expectation(&identity, &record_instance(state)),
            &vault,
            &source,
            &coverage,
            false,
        )
        .is_err_and(|error| error.retryable || blocked_retry_due(Some(&records), &vault.uid))
        {
            return Ok(Some(vault.uid));
        }
    }
    Ok(None)
}

fn eligible_background_root(state: &DaemonState, vault: &Vault) -> bool {
    let path = Path::new(&vault.root_path);
    watched_root(state, path)
        .and_then(|watched| require_background_root(state, path, watched))
        .is_ok()
}

pub(super) fn migrate_background(state: &DaemonState, vault_uid: &str) -> anyhow::Result<()> {
    let gate = state.write_gate.blocking_lock("vault_derivation");
    let vault = state.store.lookup_vault(vault_uid)?;
    let root = Path::new(&vault.root_path);
    let expected = watched_root(state, root)?;
    require_background_root(state, root, expected)?;
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    let source = filesystem_source(Path::new(&vault.root_path))?;
    heal_ambient_default(state, &identity)?;
    let records = load_or_empty(state, &identity)?;
    let coverage = coverage_for_vault(
        &vault,
        &source,
        &extra_ignore(state),
        note_limits(state).max_note_bytes(),
        Some(&records),
        CoverageScope::LegacyIndexedInventory,
    )?;
    if policy_reconciliation_needed(records.vaults.get(&vault.uid), &coverage) {
        match markdown_derivation::admit_vault(
            Some(&records),
            &expectation(&identity, &record_instance(state)),
            &vault,
            &source,
            &coverage,
            false,
        ) {
            Ok(()) => return Ok(()),
            Err(error) if error.retryable || blocked_retry_due(Some(&records), &vault.uid) => {}
            Err(error) => return Err(error.into()),
        }
        // Full refresh may yield to a watcher that owns publication. Never
        // wait for that publication while retaining the daemon write gate.
        drop(gate);
        return reconcile_policy_named(state, vault_uid, expected);
    }
    migrate_named_with_gate(state, vault_uid, true, DerivationRoot::Background(expected))
}

#[cfg(test)]
pub(super) fn migrate_named(state: &DaemonState, vault_uid: &str) -> anyhow::Result<()> {
    migrate_named_with_gate(state, vault_uid, false, DerivationRoot::Explicit)
}

fn migrate_named_with_gate(
    state: &DaemonState,
    vault_uid: &str,
    gate_held: bool,
    derivation_root: DerivationRoot,
) -> anyhow::Result<()> {
    let vault = state
        .store
        .list_vaults(None)?
        .into_iter()
        .find(|vault| vault.uid == vault_uid)
        .ok_or_else(|| anyhow::anyhow!("vault disappeared before derivation"))?;
    let identity = state
        .store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity is absent"))?;
    let source = filesystem_source(Path::new(&vault.root_path))?;
    let extra = extra_ignore(state);
    let max_note_bytes = note_limits(state).max_note_bytes();
    heal_ambient_default(state, &identity)?;
    let records = load_or_empty(state, &identity)?;
    let coverage = coverage_for_vault(
        &vault,
        &source,
        &extra,
        max_note_bytes,
        Some(&records),
        CoverageScope::LegacyIndexedInventory,
    )?;
    match markdown_derivation::admit_vault(
        Some(&records),
        &expectation(&identity, &record_instance(state)),
        &vault,
        &source,
        &coverage,
        false,
    ) {
        Ok(()) => Ok(()),
        Err(error) if error.retryable || blocked_retry_due(Some(&records), &vault.uid) => {
            migrate_vault(
                state,
                &vault,
                &extra,
                max_note_bytes,
                CoverageScope::LegacyIndexedInventory,
                gate_held,
                derivation_root,
            )
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn http_max_note_bytes(state: &DaemonState) -> u64 {
    note_limits(state).max_note_bytes()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use nestweaver_schema::vault_uid;
    use std::collections::BTreeMap;

    type PhaseHook = Box<dyn Fn(&'static str)>;

    thread_local! {
        static PHASE_HOOK: std::cell::RefCell<Option<PhaseHook>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Run `hook` on this thread at every derivation phase change, so a test
    /// can observe status from inside a real migration.
    pub(in super::super) fn set_phase_hook(hook: Option<PhaseHook>) {
        PHASE_HOOK.with(|slot| *slot.borrow_mut() = hook);
    }

    pub(super) fn observe_phase(_db_path: &Path, phase: &'static str) {
        PHASE_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow().as_ref() {
                hook(phase);
            }
        });
    }

    /// nw-1066: only the vault with a live in-progress entry is marked as
    /// re-deriving; a queued (Pending) vault keeps its actionable row with a
    /// hint, and a Blocked or unrecorded vault stays actionable.
    #[test]
    fn re_deriving_vaults_are_not_listed_as_needing_a_manual_refresh() {
        let remedy = "Run a full brain refresh for this vault under its matching configuration";
        let rows = || {
            serde_json::json!({"index_compatibility": {"vault_refresh_required": [
                {"vault_uid": "vlt:active", "remedy": remedy},
                {"vault_uid": "vlt:queued", "remedy": remedy},
                {"vault_uid": "vlt:blocked", "remedy": remedy},
                {"vault_uid": "vlt:unrecorded", "remedy": remedy},
            ]}})
        };
        let in_progress = serde_json::json!({"vault_uid": "vlt:active", "phase": "recording",
            "elapsed_seconds": 9, "indexed_notes": 4});
        let phase_of = |uid: &str| match uid {
            "vlt:queued" => Some(DerivationPhase::Pending),
            "vlt:blocked" => Some(DerivationPhase::Blocked),
            _ => None,
        };
        let mut value = rows();
        reconcile_vault_refresh_rows(&mut value, &in_progress, phase_of, false);
        let rows = value["index_compatibility"]["vault_refresh_required"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 4, "the JSON rows are kept");
        assert_eq!(rows[0]["re_deriving"], true);
        assert_eq!(rows[0]["phase"], "recording");
        assert_eq!(rows[0]["indexed_notes"], 4);
        // A Pending/Running record with no matching in-progress entry may be
        // stuck (an unreadable root, an interrupted run): the row stays
        // actionable and only gains a hint.
        assert!(rows[1].get("re_deriving").is_none(), "{}", rows[1]);
        assert_eq!(rows[1]["queued"], true);
        assert_eq!(rows[1]["remedy"], remedy);
        assert_eq!(
            rows[1]["hint"],
            "the daemon normally re-derives this after an upgrade; if it does not clear, run a full refresh"
        );
        for blocked in [&rows[2], &rows[3]] {
            assert!(blocked.get("re_deriving").is_none(), "{blocked}");
            assert_eq!(blocked["remedy"], remedy);
        }

        // A read-only daemon derives nothing: a queued vault stays actionable.
        let mut value = rows_for_read_only();
        reconcile_vault_refresh_rows(&mut value, &serde_json::Value::Null, phase_of, true);
        assert!(
            value["index_compatibility"]["vault_refresh_required"][0]
                .get("re_deriving")
                .is_none()
        );
    }

    fn rows_for_read_only() -> serde_json::Value {
        serde_json::json!({"index_compatibility": {"vault_refresh_required": [
            {"vault_uid": "vlt:queued", "remedy": "r"}]}})
    }

    #[test]
    fn coverage_for_vault_does_not_downgrade_recorded_full_to_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vault = Vault {
            uid: vault_uid("brain", root.to_str().unwrap()),
            name: "vault".into(),
            root_path: root.display().to_string(),
            instance_id: "brain".into(),
        };
        let source = markdown_derivation::SourceIdentity {
            provider: markdown_derivation::SourceProvider::Filesystem,
            canonical_root: root.display().to_string(),
            provider_repo_uid: None,
        };
        let full = coverage_identity(root, &[], 1024, CoverageScope::FullRegisteredPolicy).unwrap();
        let records = DerivationRecords {
            vaults: BTreeMap::from([(
                vault.uid.clone(),
                VaultDerivationRecord::pending(&vault, source.clone(), full.clone()),
            )]),
        };
        let coverage = coverage_for_vault(
            &vault,
            &source,
            &[],
            1024,
            Some(&records),
            CoverageScope::LegacyIndexedInventory,
        )
        .unwrap();
        assert_eq!(coverage.scope, CoverageScope::FullRegisteredPolicy);
        assert_eq!(coverage.policy_digest, full.policy_digest);
    }

    #[test]
    fn block_record_backs_off_exponentially_to_a_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vault = Vault {
            uid: vault_uid("brain", root.to_str().unwrap()),
            name: "vault".into(),
            root_path: root.display().to_string(),
            instance_id: "brain".into(),
        };
        let source = markdown_derivation::SourceIdentity {
            provider: markdown_derivation::SourceProvider::Filesystem,
            canonical_root: root.display().to_string(),
            provider_repo_uid: None,
        };
        let coverage =
            coverage_identity(root, &[], 1024, CoverageScope::LegacyIndexedInventory).unwrap();
        let mut record = VaultDerivationRecord::pending(&vault, source, coverage);
        let delays: Vec<u64> = (0..10)
            .map(|_| {
                block_record_at(
                    &mut record,
                    markdown_derivation::BlockedReason::SourceUnavailable,
                    1_000,
                );
                record.retry_after_unix_seconds.unwrap() - 1_000
            })
            .collect();
        assert_eq!(delays, [30, 60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]);
        assert_eq!(record.attempts, 10);
        assert_eq!(record.phase, DerivationPhase::Blocked);
    }
}
