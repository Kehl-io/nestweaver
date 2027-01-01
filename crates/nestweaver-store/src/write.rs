use std::path::Path;

use nestweaver_schema::{
    Contract, EdgeType, File, Heading, Note, Project, Repo, ResolvedEdge, Section, Service, Symbol,
    Tag, Vault,
    uid::{
        file_uid, project_uid, repo_uid, service_uid, symbol_uid_ordinal, symbol_uid_with_ordinal,
        vault_uid,
    },
};
use serde_json;

use crate::db::GraphStore;
use crate::error::StoreError;

/// Two scalar-PK statements tied to one caller-owned connection. No old
/// edge rows are cached between reads, and each result is drained before reuse.
pub struct CrossDomainEdgeReader<'connection, 'database> {
    conn: &'connection crate::db::StoreConnection<'database>,
    statements: [crate::db::StoreStatement<'connection>; 2],
}

#[cfg(test)]
thread_local! {
    static SIDECAR_READ_PREPARES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl CrossDomainEdgeReader<'_, '_> {
    pub fn read(
        &mut self,
        note_uid: &str,
    ) -> Result<Vec<(String, String, f32, String)>, StoreError> {
        let mut edges = Vec::new();
        for statement in &mut self.statements {
            let rows = self
                .conn
                .execute(
                    statement,
                    vec![("uid", lbug::Value::String(note_uid.into()))],
                )
                .map_err(|e| StoreError::Query(format!("read sidecars: {e}")))?;
            for row in rows {
                let text = |at: usize| match row.get(at) {
                    Some(lbug::Value::String(value)) => Ok(value.clone()),
                    _ => Err(StoreError::Query("invalid sidecar string".into())),
                };
                let confidence = match row.get(2) {
                    Some(lbug::Value::Float(value)) => *value,
                    Some(lbug::Value::Double(value)) => *value as f32,
                    _ => return Err(StoreError::Query("invalid sidecar confidence".into())),
                };
                edges.push((text(0)?, text(1)?, confidence, text(3)?));
            }
        }
        Ok(edges)
    }
}

/// Atomic server-reader publication metadata. Cleanup is restricted to the
/// repository identity and bare-root vault identified by this replacement.
#[derive(Debug, Clone)]
pub struct RepoStrategyReplacement {
    pub repo: Repo,
    pub bare_root: String,
    pub policy: String,
    pub to_vault: bool,
    pub remove_opposite: bool,
}

#[cfg(test)]
thread_local! {
    static FAIL_STRATEGY_AFTER_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// nw-655. What a regex scope acknowledgement established.
///
/// A publication whose scope was advanced by a concurrent writer is NOT an
/// error: the writer's `mark_regex_scope_dirty_on` re-queued the scope in the
/// same transaction that advanced it, so the newer epoch is already owned by
/// the next refresh pass. It used to be a `StoreError::Query`, which made
/// `index --with-trigrams` exit 1 after committing whenever the vault watcher
/// published mid-refresh — for a scope the index never touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegexAck {
    Acknowledged,
    /// The scope's desired epoch moved past the one just published.
    Superseded {
        desired: u64,
    },
}

/// Commit an acknowledgement, or roll back one that was superseded or failed.
/// A superseded acknowledgement wrote nothing, and rolling back keeps the
/// concurrent writer's outbox row exactly as it left it.
fn finish_regex_ack(
    store: &GraphStore,
    conn: &crate::db::StoreConnection<'_>,
    result: Result<RegexAck, StoreError>,
) -> Result<RegexAck, StoreError> {
    match result {
        Ok(RegexAck::Acknowledged) => {
            store.commit_transaction(conn)?;
            Ok(RegexAck::Acknowledged)
        }
        Ok(superseded @ RegexAck::Superseded { .. }) => {
            let _ = store.rollback_transaction(conn);
            Ok(superseded)
        }
        Err(error) => {
            let _ = store.rollback_transaction(conn);
            Err(error)
        }
    }
}

/// CSV options pinned on every `COPY … FROM` in this module.
///
/// lbug defaults to CSV dialect auto-detection, and its detector samples only
/// the **first 256 rows**. We write with the `csv` crate's `QuoteStyle::Necessary`,
/// so a field is quoted only when it contains a delimiter, a quote, or a newline.
/// When no row inside that 256-row sample needs quoting, the detector's
/// `everQuoted` flag stays false and it disables the quote character entirely —
/// after which every later `"`-quoted field is split naively on its embedded
/// commas and the whole row shifts columns. That is silent, deterministic data
/// corruption, not an unlucky sniff: a repo UID landing in a FLOAT column is the
/// observed symptom. `HEADER` rides the same detector and its failure mode is a
/// silently dropped first data row.
///
/// Each option below sets lbug's matching `setDelim`/`setQuote`/`setEscape`/
/// `setHeader` flag, and those flags are exactly what suppress the corresponding
/// auto-detection. `ESCAPE='"'` (not a backslash) because the `csv` crate
/// defaults to `double_quote(true)` — it escapes a quote by doubling it.
///
/// Do not "simplify" this back to bare `(PARALLEL=FALSE)`. Any new COPY site in
/// this module must use it.
const COPY_CSV_OPTS: &str = "(PARALLEL=FALSE, DELIM=',', QUOTE='\"', ESCAPE='\"', HEADER=false)";

fn unique_uid_set<'a>(
    entity: &str,
    uids: impl IntoIterator<Item = &'a str>,
) -> Result<std::collections::HashSet<&'a str>, StoreError> {
    let mut unique = std::collections::HashSet::new();
    for uid in uids {
        if !unique.insert(uid) {
            return Err(StoreError::Query(format!(
                "duplicate {entity} uid in replacement input: {uid}"
            )));
        }
    }
    Ok(unique)
}

fn validate_edge_pairs(
    relationship: &str,
    edges: &[(&str, &str)],
    valid_sources: &std::collections::HashSet<&str>,
    valid_targets: &std::collections::HashSet<&str>,
) -> Result<(), StoreError> {
    for (source, target) in edges {
        if !valid_sources.contains(*source) || !valid_targets.contains(*target) {
            return Err(StoreError::Query(format!(
                "{relationship} endpoint is outside replacement input: {source} -> {target}"
            )));
        }
    }
    Ok(())
}

fn same_materialized_note(existing: &Note, desired: &Note) -> bool {
    existing.uid == desired.uid
        && existing.vault_uid == desired.vault_uid
        && existing.file_path == desired.file_path
        && existing.title == desired.title
        && existing.note_kind == desired.note_kind
        && existing.word_count == desired.word_count
        && existing.content_hash == desired.content_hash
        && existing.frontmatter == desired.frontmatter
        && existing.frontmatter_raw == desired.frontmatter_raw
        && existing.created_at == desired.created_at
        && existing.modified_at == desired.modified_at
}

fn same_materialized_heading(existing: &Heading, desired: &Heading) -> bool {
    existing.uid == desired.uid
        && existing.note_uid == desired.note_uid
        && existing.level == desired.level
        && existing.text == desired.text
        && existing.slug == desired.slug
        && existing.start_line == desired.start_line
        && existing.end_line == desired.end_line
        && existing.content_hash == desired.content_hash
}

fn same_materialized_section(existing: &Section, desired: &Section) -> bool {
    existing.uid == desired.uid
        && existing.note_uid == desired.note_uid
        && existing.heading_uid == desired.heading_uid
        && existing.start_line == desired.start_line
        && existing.end_line == desired.end_line
        && existing.text_hash == desired.text_hash
        && existing.text_content == desired.text_content
        && existing.word_count == desired.word_count
}

/// `Meta.key` prefix for the per-repo contract-derivation failure marker.
///
/// The full key is `<prefix><repo_uid>`. Contract derivation is best-effort at
/// index time, but drift is recomputed at QUERY time from stored `Contract`
/// rows — and an empty contract set looks identical whether the repo declares
/// no routes or its derivation blew up. This marker is the only thing that
/// carries that distinction across the two, so it is written by the indexer and
/// read by [`GraphStore::contract_derivation_failures`].
pub const CONTRACT_DERIVATION_FAILED_PREFIX: &str = "contract_derivation_failed:";
/// Current repository-scoped Contract identity generation.
pub const CONTRACT_DERIVATION_GENERATION: &str = "2";
pub const CONTRACT_DERIVATION_GENERATION_KEY: &str = "contract_derivation_generation";
/// Per-repo debt left by the global v1 -> v2 Contract identity migration.
pub const CONTRACT_DERIVATION_DEBT_PREFIX: &str = "contract_derivation_debt:";

/// `Meta.key` prefix for the per-repo "publication incomplete" debt.
///
/// A non-forced `index` publishes in several store transactions (per-file
/// deletes, bulk insert, resolved edges, contracts, SHA). A process killed
/// between them leaves a graph that is neither the old nor the new one, and
/// nothing in the committed rows says so: the SHA may already match HEAD and
/// the filemeta sidecar may already describe the new files. The indexer
/// commits this row BEFORE its first graph mutation and deletes it only after
/// the run's last write, so a surviving row means "this repo's graph may be
/// partial". It is read by [`GraphStore::repo_index_incomplete`] (stale-check
/// `incomplete`, `needs_reindex`) and makes the next index a full replacement.
pub const REPO_PUBLICATION_INCOMPLETE_PREFIX: &str = "repo_publication_incomplete:";
pub(crate) const REPO_RESOLVER_INPUTS_PREFIX: &str = "repo-resolver-inputs:";

/// What a classified destructive store mutation can prove about durable state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationDisposition {
    ConfirmedNoChange,
    CommittedComplete,
    CommittedPartial,
    Ambiguous,
}

/// A mutation-stage error retained on a structured partial or ambiguous result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationFailure {
    pub stage: String,
    pub message: String,
}

impl MutationFailure {
    fn new(stage: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self {
            stage: stage.into(),
            message: error.to_string(),
        }
    }
}

/// A destructive store result that never uses `Err` to imply rollback after a
/// possible durable mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationOutcome<T> {
    pub disposition: MutationDisposition,
    pub confirmed_changed: bool,
    pub value: T,
    pub primary_failure: Option<MutationFailure>,
    pub mutation_warnings: Vec<MutationFailure>,
}

/// Confirmed graph mutation performed by a vault cascade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeleteVaultCascadeOutcome {
    pub notes_deleted: usize,
    pub changed: bool,
}

/// Snapshot-derived counts retained by a classified Repo cascade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteRepoCascadeOutcome {
    pub repo_uid: String,
    pub files_deleted: usize,
    pub symbols_deleted: usize,
}

/// What the store can prove about a Project cascade after the transaction
/// attempt completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectMutationDisposition {
    /// No graph mutation was attempted (including a missing Project).
    ConfirmedUnchanged,
    /// A mutation was attempted and a subsequent rollback succeeded.
    ConfirmedRolledBack,
    /// The transaction committed successfully.
    Changed,
    /// The database may have committed or a required rollback could not be
    /// confirmed. Callers must reconcile against graph liveness.
    Ambiguous,
}

/// Whether an atomic Project-subgraph replacement published new graph state.
///
/// The engine uses this proof to publish exactly one new graph generation for
/// a committed materialization, while keeping an idempotent rerun at the
/// current generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplaceMaterializedProjectsOutcome {
    pub disposition: ProjectMutationDisposition,
}

impl ReplaceMaterializedProjectsOutcome {
    pub fn changed(self) -> bool {
        self.disposition == ProjectMutationDisposition::Changed
    }
}

/// A failed materialized-Project replacement together with the strongest
/// final-state proof available to publication callers.
#[derive(Debug)]
pub struct ReplaceMaterializedProjectsError {
    pub disposition: ProjectMutationDisposition,
    pub primary: StoreError,
}

impl ReplaceMaterializedProjectsError {
    fn unchanged(primary: StoreError) -> Self {
        Self {
            disposition: ProjectMutationDisposition::ConfirmedUnchanged,
            primary,
        }
    }

    fn restored(primary: StoreError) -> Self {
        Self {
            disposition: ProjectMutationDisposition::ConfirmedRolledBack,
            primary,
        }
    }

    fn ambiguous(primary: StoreError) -> Self {
        Self {
            disposition: ProjectMutationDisposition::Ambiguous,
            primary,
        }
    }
}

impl std::fmt::Display for ReplaceMaterializedProjectsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Project materialization ({:?}) failed: {}",
            self.disposition, self.primary
        )
    }
}

impl std::error::Error for ReplaceMaterializedProjectsError {}

impl From<StoreError> for ReplaceMaterializedProjectsError {
    fn from(primary: StoreError) -> Self {
        Self::unchanged(primary)
    }
}

/// Confirmed result of an atomic Project cascade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteProjectCascadeOutcome {
    pub project_uid: String,
    pub project_name: Option<String>,
    pub disposition: ProjectMutationDisposition,
}

/// A failed Project cascade together with the strongest mutation guarantee
/// the store can make.
#[derive(Debug)]
pub struct DeleteProjectCascadeError {
    pub project_uid: String,
    pub project_name: Option<String>,
    pub disposition: ProjectMutationDisposition,
    pub primary: StoreError,
    pub rollback: Option<StoreError>,
}

impl std::fmt::Display for DeleteProjectCascadeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Project cascade deletion for {} ({:?}) failed: {}",
            self.project_uid, self.disposition, self.primary
        )?;
        if let Some(project_name) = &self.project_name {
            write!(formatter, "; project_name={project_name}")?;
        }
        if let Some(rollback) = &self.rollback {
            write!(formatter, "; rollback failed: {rollback}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DeleteProjectCascadeError {}

#[derive(Clone, Copy)]
struct ProjectCascadeQueries {
    begin: &'static str,
    repeat_begin: bool,
    lookup: &'static str,
    delete: &'static str,
    omit_delete_params: bool,
    commit: &'static str,
    repeat_commit: bool,
    rollback: &'static str,
}

impl Default for ProjectCascadeQueries {
    fn default() -> Self {
        Self {
            begin: "BEGIN TRANSACTION",
            repeat_begin: false,
            lookup: "MATCH (p:Project {uid: $uid}) RETURN p.uid, p.name",
            delete: "MATCH (p:Project {uid: $uid}) DETACH DELETE p",
            omit_delete_params: false,
            commit: "COMMIT",
            repeat_commit: false,
            rollback: "ROLLBACK",
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct ProjectCascadeFaults {
    begin: bool,
    lookup: bool,
    lookup_uid_mismatch: bool,
    lookup_uid_malformed: bool,
    lookup_name_malformed: bool,
    before_mutation: bool,
    detach: bool,
    commit: bool,
    rollback: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct VaultCascadeFaults {
    before_delete: bool,
    commit_before: bool,
    commit_after: bool,
    probe: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct RepoCascadeFaults {
    bulk_commit_after: bool,
    after_bulk: bool,
    before_root: bool,
    root_ack_after: bool,
    probe: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct PurgeInstanceFaults {
    before_repo: Option<usize>,
    before_vault: Option<usize>,
    orphan_commit_after: Option<usize>,
    orphan_probe: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct MergeInstanceFaults {
    before_graph: bool,
    after_repo: Option<usize>,
    after_graph: bool,
    verify: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PurgeOrphanTarget {
    label: &'static str,
    uid: String,
    code: bool,
}

#[derive(Clone, Debug, Default)]
struct PurgeInstancePlan {
    repos: Vec<Repo>,
    vaults: Vec<Vault>,
    projects: Vec<Project>,
    orphan_targets: Vec<PurgeOrphanTarget>,
    code_repo_uids: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct VaultDeletionSnapshot {
    vault_uids: std::collections::BTreeSet<String>,
    note_uids: std::collections::BTreeSet<String>,
    tag_uids: std::collections::BTreeSet<String>,
}

impl VaultDeletionSnapshot {
    fn is_empty(&self) -> bool {
        self.vault_uids.is_empty() && self.note_uids.is_empty() && self.tag_uids.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExactSnapshotState {
    WhollyLive,
    WhollyAbsent,
    Mixed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RepoDeletionSnapshot {
    repo_uids: std::collections::BTreeSet<String>,
    file_uids: std::collections::BTreeSet<String>,
    symbol_uids: std::collections::BTreeSet<String>,
    service_uids: std::collections::BTreeSet<String>,
    contract_uids: std::collections::BTreeSet<String>,
}

impl RepoDeletionSnapshot {
    fn is_empty(&self) -> bool {
        self.repo_uids.is_empty()
            && self.file_uids.is_empty()
            && self.symbol_uids.is_empty()
            && self.service_uids.is_empty()
            && self.contract_uids.is_empty()
    }

    fn is_subset_of(&self, other: &Self) -> bool {
        self.repo_uids.is_subset(&other.repo_uids)
            && self.file_uids.is_subset(&other.file_uids)
            && self.symbol_uids.is_subset(&other.symbol_uids)
            && self.service_uids.is_subset(&other.service_uids)
            && self.contract_uids.is_subset(&other.contract_uids)
    }
}

/// One recorded unresolved wikilink:
/// `(uid, source_note_uid, source_path, source_title, wikilink_text)`.
pub type UnresolvedWikilinkRecord = (String, String, String, String, String);

/// One captured wikilink edge: `(source_section_uid, target_node_uid,
/// confidence, display_text, link_target)`.
///
/// `display_text` is what a reader sees, `link_target` is what resolution acted
/// on; for `[[Home|workspace]]` those are "workspace" and "Home" (nw-122).
pub type WikilinkEdgeRecord = (String, String, f32, String, String);

/// A vault whose notes were discarded during a collision in instance merge.
/// When two instances have vaults at the same root_path, the vault with
/// fewer notes loses and its notes are cascade-deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscardedVault {
    pub root_path: String,
    pub notes_discarded: usize,
}

/// Result of [`GraphStore::merge_instance_ids`].
///
/// `repos_moved` lists the identifier (display name if set, else url) of
/// every Repo node that was re-minted under the target instance. Source code
/// graph rows are removed before each Repo is re-minted, so the caller must
/// force re-index every repo in this list — see
/// [`MergeResult::repos_need_reindex`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeResult {
    pub vaults: usize,
    pub repos: usize,
    pub projects: usize,
    pub discarded: Vec<DiscardedVault>,
    /// Identifiers of repos re-minted under the target instance. Their graph
    /// rows were removed and must be rebuilt by a forced re-index.
    pub repos_moved: Vec<String>,
    /// Source repo UIDs whose derived graph rows were deleted during migration.
    /// The daemon uses these keys to remove per-repo sidecar slices.
    pub repo_uids_removed: Vec<String>,
}

/// A deterministic source-to-destination UID mapping produced by an instance
/// merge. File and Symbol rows are removed by the merge and rebuilt by the
/// required re-index, but their target UIDs are still deterministic from the
/// graph rows present at merge preflight.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceUidRemap {
    pub source_uid: String,
    pub destination_uid: String,
}

/// Stable identity used to attach authored metadata after a merge-required
/// force re-index recreates a node under an actual (possibly line-shifted) UID.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum InstanceUidHandoffIdentity {
    File {
        destination_repo_uid: String,
        path: String,
    },
    Service {
        destination_repo_uid: String,
        name: String,
    },
    Symbol {
        destination_repo_uid: String,
        canonical_id: Option<String>,
        file_path: String,
        name: String,
        kind: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceUidHandoff {
    pub source_uid: String,
    pub predicted_destination_uid: String,
    pub identity: InstanceUidHandoffIdentity,
}

/// Durable Repo payload needed to resume the delete-before-insert crash window
/// in a non-transactional instance merge.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceRepoRecovery {
    pub source_uid: String,
    pub destination_uid: String,
    pub url: String,
    pub staleness_commits_behind: u32,
    pub name: Option<String>,
    pub root_path: Option<String>,
}

/// Durable Vault payload needed to resume the delete-before-insert crash
/// window in a non-transactional instance merge. Children are intentionally
/// not captured: a recovered empty Vault is reindexed after the merge.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceVaultRecovery {
    pub source_uid: String,
    pub destination_uid: String,
    pub name: String,
    pub root_path: String,
}

/// Durable Project payload needed to resume the delete-before-insert crash
/// window in a non-transactional instance merge.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceProjectRecovery {
    pub source_uid: String,
    pub destination_uid: String,
    pub name: String,
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstanceUidMigrationPlan {
    pub remaps: Vec<InstanceUidRemap>,
    pub handoffs: Vec<InstanceUidHandoff>,
    pub repo_recoveries: Vec<InstanceRepoRecovery>,
    pub vault_recoveries: Vec<InstanceVaultRecovery>,
    pub project_recoveries: Vec<InstanceProjectRecovery>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstanceUidRemapPlanState {
    Prepared,
    PartiallyApplied,
    Applied,
}

#[derive(Clone, Debug)]
struct InstanceProjectMergePlan {
    winner: Project,
    winner_preexists: bool,
    recovery_source_uid: Option<String>,
    source_count: usize,
    remaps: Vec<InstanceUidRemap>,
}

impl MergeResult {
    /// True when the merge re-minted one or more Repo nodes. The caller should
    /// instruct the user to force re-index each repo listed in
    /// [`MergeResult::repos_moved`].
    pub fn repos_need_reindex(&self) -> bool {
        !self.repos_moved.is_empty()
    }
}

/// Result of [`GraphStore::reparent_vault`].
#[derive(Debug)]
pub struct ReparentVaultResult {
    pub notes_migrated: usize,
    pub headings_migrated: usize,
    pub sections_migrated: usize,
    pub tags_migrated: usize,
}

/// Result of [`GraphStore::purge_instance`]. Reports how many top-level
/// rows were cascade-deleted from the graph for the given instance,
/// plus a separate count for orphan nodes (Symbol/File/Service/Note/
/// Heading/Section/Tag rows whose UID prefix encodes the instance but
/// whose parent Repo or Vault no longer exists — typically left behind
/// by a partially-applied `instance merge`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PurgeInstanceResult {
    pub repos: usize,
    pub files: usize,
    pub symbols: usize,
    pub vaults: usize,
    pub notes: usize,
    pub projects: usize,
    pub orphans_swept: usize,
    /// Orphaned code rows removed without a top-level Repo registry entry.
    pub code_orphans_swept: usize,
    /// Repo UIDs referenced by code rows removed during the purge, including
    /// orphan-only code whose top-level Repo registry row was already absent.
    pub code_repo_uids: Vec<String>,
}

/// Encode a Symbol's `framework_hint` as the `"framework:role"` string the
/// `framework_hint` column stores. Returns an empty string when absent.
fn encode_framework_hint(symbol: &Symbol) -> String {
    match &symbol.framework_hint {
        Some(h) => format!("{}:{}", h.framework, h.role),
        None => String::new(),
    }
}

// ── CSV writers for COPY FROM bulk loading ──────────────────────────────────

/// Write Symbol rows to a CSV file (no header row).
/// Column order: uid, name, kind, repo_uid, file_path, start_line, end_line,
/// signature, summary, content_hash, pagerank_score, is_entry_point,
/// entry_point_kind, framework_hint, canonical_id, visibility
fn write_symbols_csv(symbols: &[Symbol], path: &Path) -> Result<(), StoreError> {
    let f = std::fs::File::create(path)
        .map_err(|e| StoreError::Query(format!("create symbols csv: {e}")))?;
    let mut wtr = csv::WriterBuilder::new().has_headers(false).from_writer(f);
    for s in symbols {
        let kind = s.kind.to_string();
        let start_line = s.start_line.to_string();
        let end_line = s.end_line.to_string();
        let summary = s.summary.clone().unwrap_or_default();
        let pagerank = s.pagerank_score.unwrap_or(0.0).to_string();
        let is_ep = if s.is_entry_point { "true" } else { "false" };
        let epk = s
            .entry_point_kind
            .map(|k| k.to_string())
            .unwrap_or_default();
        let fh = encode_framework_hint(s);
        let canonical = s.canonical_id.clone().unwrap_or_default();
        let visibility = s.visibility.to_string();
        wtr.write_record([
            &s.uid,
            &s.name,
            &kind,
            &s.repo_uid,
            &s.file_path,
            &start_line,
            &end_line,
            &s.signature,
            &summary,
            &s.content_hash,
            &pagerank,
            is_ep,
            &epk,
            &fh,
            &canonical,
            &visibility,
        ])
        .map_err(|e| StoreError::Query(format!("write symbol row: {e}")))?;
    }
    wtr.flush()
        .map_err(|e| StoreError::Query(format!("flush symbols csv: {e}")))?;
    Ok(())
}

/// Write File rows to a CSV file (no header row).
/// Column order: uid, path, repo_uid, content_hash
fn write_files_csv(files: &[File], path: &Path) -> Result<(), StoreError> {
    let f = std::fs::File::create(path)
        .map_err(|e| StoreError::Query(format!("create files csv: {e}")))?;
    let mut wtr = csv::WriterBuilder::new().has_headers(false).from_writer(f);
    for file in files {
        wtr.write_record([&file.uid, &file.path, &file.repo_uid, &file.content_hash])
            .map_err(|e| StoreError::Query(format!("write file row: {e}")))?;
    }
    wtr.flush()
        .map_err(|e| StoreError::Query(format!("flush files csv: {e}")))?;
    Ok(())
}

/// Write Service rows to a CSV file (no header row).
/// Column order: uid, name, repo_uid, summary, summary_hash
fn write_services_csv(services: &[Service], path: &Path) -> Result<(), StoreError> {
    let f = std::fs::File::create(path)
        .map_err(|e| StoreError::Query(format!("create services csv: {e}")))?;
    let mut wtr = csv::WriterBuilder::new().has_headers(false).from_writer(f);
    for svc in services {
        wtr.write_record([
            &svc.uid,
            &svc.name,
            &svc.repo_uid,
            svc.summary.as_deref().unwrap_or(""),
            svc.summary_hash.as_deref().unwrap_or(""),
        ])
        .map_err(|e| StoreError::Query(format!("write service row: {e}")))?;
    }
    wtr.flush()
        .map_err(|e| StoreError::Query(format!("flush services csv: {e}")))?;
    Ok(())
}

/// Write Contract rows to a CSV file (no header row).
/// Column order: uid, kind, verb, path, operation_id, repo_uid, source_path, confidence
fn write_contracts_csv(contracts: &[Contract], path: &Path) -> Result<(), StoreError> {
    let f = std::fs::File::create(path)
        .map_err(|e| StoreError::Query(format!("create contracts csv: {e}")))?;
    let mut wtr = csv::WriterBuilder::new().has_headers(false).from_writer(f);
    for c in contracts {
        let conf = c.confidence.to_string();
        wtr.write_record([
            &c.uid,
            &c.kind,
            c.verb.as_deref().unwrap_or(""),
            c.path.as_deref().unwrap_or(""),
            c.operation_id.as_deref().unwrap_or(""),
            &c.repo_uid,
            &c.source_path,
            &conf,
        ])
        .map_err(|e| StoreError::Query(format!("write contract row: {e}")))?;
    }
    wtr.flush()
        .map_err(|e| StoreError::Query(format!("flush contracts csv: {e}")))?;
    Ok(())
}

/// Write edge (from_pk, to_pk) pairs to a CSV file (no header row).
fn write_edge_pair_csv(edges: &[(&str, &str)], path: &Path) -> Result<(), StoreError> {
    let f = std::fs::File::create(path)
        .map_err(|e| StoreError::Query(format!("create edge csv: {e}")))?;
    let mut wtr = csv::WriterBuilder::new().has_headers(false).from_writer(f);
    for (from_pk, to_pk) in edges {
        wtr.write_record([from_pk, to_pk])
            .map_err(|e| StoreError::Query(format!("write edge row: {e}")))?;
    }
    wtr.flush()
        .map_err(|e| StoreError::Query(format!("flush edge csv: {e}")))?;
    Ok(())
}

// Keep tiny incremental writes on prepared CREATE. Larger groups amortize
// dispatch through bounded parameterized UNWIND statements. The crossover is
// measured on this actual path, including its binding and transaction costs.
const RESOLVED_EDGE_BATCH_THRESHOLD: usize = 1024;
const RESOLVED_EDGE_ROWS_PER_STATEMENT: usize = 512;

fn resolved_edge_labels(edge_type: EdgeType) -> Result<(&'static str, &'static str), StoreError> {
    match edge_type {
        EdgeType::Calls | EdgeType::Imports | EdgeType::Extends | EdgeType::Implements
        | EdgeType::Includes | EdgeType::Uses | EdgeType::Accesses | EdgeType::MemberOf
        | EdgeType::CrossRepoLink => Ok(("Symbol", "Symbol")),
        EdgeType::ImplementsContract => Ok(("Symbol", "Contract")),
        EdgeType::Supersedes | EdgeType::DependsOn | EdgeType::CausedBy | EdgeType::RelatesTo => Ok(("Note", "Note")),
        EdgeType::Contains => Err(StoreError::Query(
            "Use insert_repo_file_edge / insert_file_symbol_edge for CONTAINS edges".to_owned(),
        )),
        EdgeType::ProjectIncludesSymbol | EdgeType::ProjectIncludesNote
        | EdgeType::ProjectHasComponent | EdgeType::ProjectHasParent => Err(StoreError::Query(
            "Use batch_insert_project_symbol_edges / batch_insert_project_note_edges / insert_project_component_edge / insert_project_parent_edge for Project edges".to_owned(),
        )),
    }
}

/// Vectorize the existing MATCH/CREATE semantics without changing transaction
/// authority. Do not use native relationship COPY here: in pinned Ladybug,
/// rolling back an append to a nonempty in-memory CSR group truncates its rows
/// but retains the unversioned CSR index ranges. A later scan can then address
/// rows past the restored group. Normal CREATE stays transaction-local until
/// commit and retains the existing caller-owned rollback behavior.
fn batch_resolved_edges_on(
    conn: &crate::db::StoreConnection<'_>,
    edges: &[ResolvedEdge],
) -> Result<(), StoreError> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<(&str, &str, &str), Vec<&ResolvedEdge>> = BTreeMap::new();
    // Validate every family before preparing or executing the first mutation.
    for edge in edges {
        let (source, target) = resolved_edge_labels(edge.edge_type)?;
        groups
            .entry((edge.edge_type.rel_table_name(), source, target))
            .or_default()
            .push(edge);
    }
    let mut prepared = Vec::new();
    for ((relationship, source, target), group) in groups {
        let properties = if relationship == "CROSS_REPO_LINK" {
            "confidence: row.conf, link_type: row.lt, evidence: row.ev"
        } else {
            "confidence: row.conf, evidence: row.ev"
        };
        // MATCH resolves against the caller's database transaction, including
        // uncommitted nodes and other repositories. Missing/wrong-label UIDs
        // yield zero rows, exactly as the original per-edge prepared path.
        // The WITH boundary keeps each endpoint in a single-node query
        // graph, enabling the pinned planner's correlated primary-key lookup.
        // A combined MATCH becomes full endpoint scans/cartesian work.
        let query = format!(
            "UNWIND $rows AS row MATCH (a:{source} {{uid: row.src}}) WITH row,a \
            MATCH (b:{target} {{uid: row.dst}}) CREATE (a)-[:{relationship} {{{properties}}}]->(b)"
        );
        let statement = conn.prepare(&query).map_err(|error| {
            StoreError::Query(format!("prepare resolved edge {relationship}: {error}"))
        })?;
        // Prepare all groups before writing: a missing schema family cannot
        // fail only after another family's rows have already been inserted.
        prepared.push((relationship, statement, group, query));
    }
    let row_type = lbug::LogicalType::Struct {
        fields: vec![
            ("src".to_owned(), lbug::LogicalType::String),
            ("dst".to_owned(), lbug::LogicalType::String),
            ("conf".to_owned(), lbug::LogicalType::Double),
            ("lt".to_owned(), lbug::LogicalType::String),
            ("ev".to_owned(), lbug::LogicalType::String),
        ],
    };
    for (relationship, mut statement, group, _query) in prepared {
        for chunk in group.chunks(RESOLVED_EDGE_ROWS_PER_STATEMENT) {
            let rows = chunk
                .iter()
                .map(|edge| {
                    let evidence = if edge.evidence.is_empty() {
                        String::new()
                    } else {
                        serde_json::to_string(&edge.evidence).unwrap_or_default()
                    };
                    lbug::Value::Struct(vec![
                        (
                            "src".to_owned(),
                            lbug::Value::String(edge.source_uid.clone()),
                        ),
                        (
                            "dst".to_owned(),
                            lbug::Value::String(edge.target_uid.clone()),
                        ),
                        (
                            "conf".to_owned(),
                            lbug::Value::Double(edge.confidence as f64),
                        ),
                        (
                            "lt".to_owned(),
                            lbug::Value::String(
                                edge.link_type
                                    .map(|kind| format!("{kind:?}"))
                                    .unwrap_or_default(),
                            ),
                        ),
                        ("ev".to_owned(), lbug::Value::String(evidence)),
                    ])
                })
                .collect();
            let bound_rows = lbug::Value::List(row_type.clone(), rows);
            #[cfg(test)]
            capture_resolved_edge_batch_plan(conn, &_query, &bound_rows)?;
            count_parameterized_write();
            conn.execute(&mut statement, vec![("rows", bound_rows)])
                .map_err(|error| {
                    StoreError::Query(format!("insert resolved edge {relationship}: {error}"))
                })?;
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static RESOLVED_EDGE_BATCH_PLANS: std::cell::RefCell<Option<Vec<(usize, String)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn capture_resolved_edge_batch_plan(
    conn: &crate::db::StoreConnection<'_>,
    query: &str,
    rows: &lbug::Value,
) -> Result<(), StoreError> {
    if !RESOLVED_EDGE_BATCH_PLANS.with(|capture| capture.borrow().is_some()) {
        return Ok(());
    }
    let mut explain = conn
        .prepare(&format!("EXPLAIN {query}"))
        .map_err(|error| StoreError::Query(format!("prepare resolved-edge plan: {error}")))?;
    let output = conn
        .execute(&mut explain, vec![("rows", rows.clone())])
        .map_err(|error| StoreError::Query(format!("explain resolved-edge plan: {error}")))?;
    let mut plan = String::new();
    for row in output {
        for value in row {
            if let lbug::Value::String(text) = value {
                plan.push_str(&text);
                plan.push('\n');
            }
        }
    }
    let count = match rows {
        lbug::Value::List(_, values) => values.len(),
        _ => unreachable!(),
    };
    RESOLVED_EDGE_BATCH_PLANS.with(|capture| {
        capture.borrow_mut().as_mut().unwrap().push((count, plan));
    });
    Ok(())
}

/// Write relationship rows `(from_pk, to_pk, confidence)` to a CSV file.
fn write_project_edge_csv(
    edges: &[(String, String)],
    confidence: f32,
    path: &Path,
) -> Result<(), StoreError> {
    let f = std::fs::File::create(path)
        .map_err(|e| StoreError::Query(format!("create project edge csv: {e}")))?;
    let mut wtr = csv::WriterBuilder::new().has_headers(false).from_writer(f);
    let confidence = confidence.to_string();
    for (from_pk, to_pk) in edges {
        wtr.write_record([from_pk, to_pk, &confidence])
            .map_err(|e| StoreError::Query(format!("write project edge row: {e}")))?;
    }
    wtr.flush()
        .map_err(|e| StoreError::Query(format!("flush project edge csv: {e}")))?;
    Ok(())
}

thread_local! {
    static PARAMETERIZED_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Parameterized write statements executed ON THIS THREAD through the
/// store's execute boundary (`exec_params` and the REFERENCES_CODE row
/// inserter), since the thread started. nw-668: an observation independent of
/// the counts a write path reports about itself, so a test can take the delta
/// around a call and catch a regression to per-row statements even if that
/// regression also misreports its own count. Thread-local, so concurrent
/// tests do not perturb each other; costs one cell increment per statement.
#[doc(hidden)]
pub fn parameterized_writes_on_this_thread() -> u64 {
    PARAMETERIZED_WRITES.with(std::cell::Cell::get)
}

fn count_parameterized_write() {
    PARAMETERIZED_WRITES.with(|count| count.set(count.get() + 1));
}

const RESOLVED_SOURCE_EDGE_TYPES: &[&str] = &[
    "CALLS",
    "IMPORTS",
    "EXTENDS_SYM",
    "IMPLEMENTS_SYM",
    "INCLUDES_SYM",
    "USES",
    "ACCESSES",
    "MEMBER_OF",
];

pub(crate) fn string_list(values: &[&str]) -> lbug::Value {
    lbug::Value::List(
        lbug::LogicalType::String,
        values.iter().map(|value| (*value).into()).collect(),
    )
}

fn exec_params(
    conn: &crate::db::StoreConnection<'_>,
    query: &str,
    params: Vec<(&str, lbug::Value)>,
) -> Result<(), StoreError> {
    let mut stmt = conn
        .prepare(query)
        .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
    count_parameterized_write();
    conn.execute(&mut stmt, params)
        .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
    Ok(())
}

/// Upper bound on REFERENCES_CODE rows bound into one `UNWIND` statement
/// (nw-668). Bounds the size of a single parameter list for a note with an
/// extreme match count; far above any normal note, so a typical flush is one
/// statement per edge kind.
pub(crate) const CROSS_DOMAIN_ROWS_PER_STATEMENT: usize = 10_000;

/// Execute `UNWIND $rows AS r <tail>` for `edges` in chunks of
/// [`CROSS_DOMAIN_ROWS_PER_STATEMENT`]; returns the statements executed.
/// `tail` sees each row as `r.src`, `r.dst`, `r.conf` and `r.origin`.
fn insert_references_code_rows_on(
    conn: &crate::db::StoreConnection<'_>,
    tail: &str,
    edges: &[(&str, &str, f32, &str)],
) -> Result<usize, StoreError> {
    if edges.is_empty() {
        return Ok(0);
    }
    let row_type = lbug::LogicalType::Struct {
        fields: vec![
            ("src".to_string(), lbug::LogicalType::String),
            ("dst".to_string(), lbug::LogicalType::String),
            ("conf".to_string(), lbug::LogicalType::Float),
            ("origin".to_string(), lbug::LogicalType::String),
        ],
    };
    let mut stmt = conn
        .prepare(&format!("UNWIND $rows AS r {tail}"))
        .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
    let mut statements = 0;
    for chunk in edges.chunks(CROSS_DOMAIN_ROWS_PER_STATEMENT) {
        let rows = chunk
            .iter()
            .map(|(src, dst, conf, origin)| {
                lbug::Value::Struct(vec![
                    ("src".to_string(), lbug::Value::String((*src).to_string())),
                    ("dst".to_string(), lbug::Value::String((*dst).to_string())),
                    ("conf".to_string(), lbug::Value::Float(*conf)),
                    (
                        "origin".to_string(),
                        lbug::Value::String((*origin).to_string()),
                    ),
                ])
            })
            .collect();
        let bound_rows = lbug::Value::List(row_type.clone(), rows);
        #[cfg(test)]
        references_code_plan_tests::capture_actual_plan(
            conn,
            &format!("UNWIND $rows AS r {tail}"),
            &bound_rows,
        )?;
        count_parameterized_write();
        conn.execute(&mut stmt, vec![("rows", bound_rows)])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        statements += 1;
    }
    Ok(statements)
}

/// Defense in depth for source display names: every vault listing echoes the
/// stored name, and one holding a NUL trips the read-side corruption canary,
/// so a single bad name made every listing (and the removal that would repair
/// it) fail. Interfaces validate first; this refuses before anything is
/// written. Empty is allowed here — it means "defaulted".
fn refuse_control_chars_in_source_name(kind: &str, name: &str) -> Result<(), StoreError> {
    if let Some(c) = name.chars().find(|c| c.is_control()) {
        return Err(StoreError::Query(format!(
            "refusing to store {kind} name with control character {}",
            c.escape_unicode()
        )));
    }
    Ok(())
}

impl GraphStore {
    fn plan_instance_project_merges(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Vec<InstanceProjectMergePlan>, StoreError> {
        let mut groups: std::collections::BTreeMap<String, (Vec<Project>, Vec<Project>)> =
            std::collections::BTreeMap::new();
        for project in self.list_projects()? {
            let entry = groups.entry(project.name.to_lowercase()).or_default();
            if project.instance_id == from {
                entry.0.push(project);
            } else if project.instance_id == to {
                entry.1.push(project);
            }
        }

        let mut plans = Vec::new();
        for (_casefolded_name, (mut sources, mut targets)) in groups {
            if sources.is_empty() {
                continue;
            }
            sources.sort_by(|left, right| {
                project_uid(to, &left.name)
                    .cmp(&project_uid(to, &right.name))
                    .then_with(|| left.uid.cmp(&right.uid))
            });
            targets.sort_by(|left, right| left.uid.cmp(&right.uid));

            let source_count = sources.len();
            let (winner, winner_preexists, recovery_source_uid) =
                if let Some(target) = targets.first() {
                    (target.clone(), true, None)
                } else {
                    let source = &sources[0];
                    (
                        Project {
                            uid: project_uid(to, &source.name),
                            name: source.name.clone(),
                            summary: source.summary.clone(),
                            instance_id: to.to_string(),
                        },
                        false,
                        Some(source.uid.clone()),
                    )
                };

            let mut remaps: Vec<InstanceUidRemap> = targets
                .into_iter()
                .skip(1)
                .chain(sources)
                .map(|project| InstanceUidRemap {
                    source_uid: project.uid,
                    destination_uid: winner.uid.clone(),
                })
                .collect();
            remaps.sort();
            plans.push(InstanceProjectMergePlan {
                winner,
                winner_preexists,
                recovery_source_uid,
                source_count,
                remaps,
            });
        }
        Ok(plans)
    }

    pub fn insert_repo(&self, repo: &Repo) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::insert_repo_on(&conn, repo)
    }

    /// Insert a Repo node using an externally-provided transaction.
    pub fn insert_repo_on(
        conn: &crate::db::StoreConnection<'_>,
        repo: &Repo,
    ) -> Result<(), StoreError> {
        refuse_control_chars_in_source_name("repo", repo.name.as_deref().unwrap_or(""))?;
        exec_params(
            conn,
            "CREATE (:Repo {uid: $uid, url: $url, indexed_sha: $sha, \
             staleness_commits_behind: $scb, instance_id: $iid, name: $name, \
             root_path: $root_path})",
            vec![
                ("uid", lbug::Value::String(repo.uid.clone())),
                ("url", lbug::Value::String(repo.url.clone())),
                ("sha", lbug::Value::String(repo.indexed_sha.clone())),
                (
                    "scb",
                    lbug::Value::Int64(repo.staleness_commits_behind as i64),
                ),
                ("iid", lbug::Value::String(repo.instance_id.clone())),
                (
                    "name",
                    lbug::Value::String(repo.name.clone().unwrap_or_default()),
                ),
                (
                    "root_path",
                    lbug::Value::String(repo.root_path.clone().unwrap_or_default()),
                ),
            ],
        )
    }

    pub fn insert_file(&self, file: &File) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::insert_file_on(&conn, file)
    }

    /// Insert a File node using an externally-provided connection (for transaction batching).
    ///
    /// Uses `MERGE` so that re-indexing a modified file upserts the node
    /// instead of failing with a duplicate primary-key error.
    pub fn insert_file_on(
        conn: &crate::db::StoreConnection<'_>,
        file: &File,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MERGE (f:File {uid: $uid}) \
             ON CREATE SET f.path = $path, f.repo_uid = $repo, f.content_hash = $hash \
             ON MATCH SET f.path = $path, f.repo_uid = $repo, f.content_hash = $hash",
            vec![
                ("uid", lbug::Value::String(file.uid.clone())),
                ("path", lbug::Value::String(file.path.clone())),
                ("repo", lbug::Value::String(file.repo_uid.clone())),
                ("hash", lbug::Value::String(file.content_hash.clone())),
            ],
        )
    }

    pub fn insert_service(&self, service: &Service) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "CREATE (:Service {uid: $uid, name: $name, repo_uid: $repo, \
             summary: $summary, summary_hash: $shash})",
            vec![
                ("uid", lbug::Value::String(service.uid.clone())),
                ("name", lbug::Value::String(service.name.clone())),
                ("repo", lbug::Value::String(service.repo_uid.clone())),
                (
                    "summary",
                    lbug::Value::String(service.summary.clone().unwrap_or_default()),
                ),
                (
                    "shash",
                    lbug::Value::String(service.summary_hash.clone().unwrap_or_default()),
                ),
            ],
        )
    }

    pub fn insert_symbol(&self, symbol: &Symbol) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let result = (|| {
            self.insert_symbol_with_conn(&conn, symbol)?;
            Self::mark_regex_scope_dirty_on(&conn, &symbol.repo_uid, false)?;
            Ok(())
        })();
        match result {
            Ok(()) => self.commit_transaction(&conn),
            Err(error) => {
                let _ = self.rollback_transaction(&conn);
                Err(error)
            }
        }
    }

    pub(crate) fn insert_symbol_with_conn(
        &self,
        conn: &crate::db::StoreConnection<'_>,
        symbol: &Symbol,
    ) -> Result<(), StoreError> {
        Self::insert_symbol_with_conn_static(conn, symbol)
    }

    /// Static version of `insert_symbol_with_conn` for use without `&self`.
    pub(crate) fn insert_symbol_with_conn_static(
        conn: &crate::db::StoreConnection<'_>,
        symbol: &Symbol,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "CREATE (:Symbol {uid: $uid, name: $name, kind: $kind, \
             repo_uid: $repo, file_path: $fp, start_line: $sl, end_line: $el, \
             signature: $sig, summary: $summary, content_hash: $hash, \
             pagerank_score: $pr, is_entry_point: $iep, entry_point_kind: $epk, \
             framework_hint: $fh, canonical_id: $cid, visibility: $vis})",
            vec![
                ("uid", lbug::Value::String(symbol.uid.clone())),
                ("name", lbug::Value::String(symbol.name.clone())),
                ("kind", lbug::Value::String(symbol.kind.to_string())),
                ("repo", lbug::Value::String(symbol.repo_uid.clone())),
                ("fp", lbug::Value::String(symbol.file_path.clone())),
                ("sl", lbug::Value::Int64(symbol.start_line as i64)),
                ("el", lbug::Value::Int64(symbol.end_line as i64)),
                ("sig", lbug::Value::String(symbol.signature.clone())),
                (
                    "summary",
                    lbug::Value::String(symbol.summary.clone().unwrap_or_default()),
                ),
                ("hash", lbug::Value::String(symbol.content_hash.clone())),
                (
                    "pr",
                    lbug::Value::Double(symbol.pagerank_score.unwrap_or(0.0)),
                ),
                (
                    "iep",
                    lbug::Value::String(
                        if symbol.is_entry_point {
                            "true"
                        } else {
                            "false"
                        }
                        .to_string(),
                    ),
                ),
                (
                    "epk",
                    lbug::Value::String(
                        symbol
                            .entry_point_kind
                            .map(|k| k.to_string())
                            .unwrap_or_default(),
                    ),
                ),
                ("fh", lbug::Value::String(encode_framework_hint(symbol))),
                (
                    "cid",
                    lbug::Value::String(symbol.canonical_id.clone().unwrap_or_default()),
                ),
                // nw-291: visibility is persisted rather than recomputed on
                // read. Without it every symbol read back as `Inferred` and the
                // nw-155 "an explicit export outranks the underscore" guard was
                // dead code.
                ("vis", lbug::Value::String(symbol.visibility.to_string())),
            ],
        )
    }

    pub fn batch_insert_symbols(&self, symbols: &[Symbol]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_symbols_on(&conn, symbols)
    }

    /// Insert symbols using an externally-provided connection (for transaction batching).
    pub fn batch_insert_symbols_on(
        conn: &crate::db::StoreConnection<'_>,
        symbols: &[Symbol],
    ) -> Result<(), StoreError> {
        if symbols.is_empty() {
            return Ok(());
        }
        let tmp_dir =
            tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
        let csv_path = tmp_dir.path().join("symbols.csv");
        write_symbols_csv(symbols, &csv_path)?;
        let csv_str = csv_path.display().to_string().replace('\\', "/");
        conn.query(&format!("COPY Symbol FROM '{csv_str}' {COPY_CSV_OPTS}"))
            .map_err(|e| StoreError::Query(format!("COPY Symbol: {e}")))?;
        Ok(())
    }

    pub fn batch_insert_files(&self, files: &[File]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_files_on(&conn, files)
    }

    /// Insert files using an externally-provided connection (for transaction batching).
    pub fn batch_insert_files_on(
        conn: &crate::db::StoreConnection<'_>,
        files: &[File],
    ) -> Result<(), StoreError> {
        if files.is_empty() {
            return Ok(());
        }
        let tmp_dir =
            tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
        let csv_path = tmp_dir.path().join("files.csv");
        write_files_csv(files, &csv_path)?;
        let csv_str = csv_path.display().to_string().replace('\\', "/");
        conn.query(&format!("COPY File FROM '{csv_str}' {COPY_CSV_OPTS}"))
            .map_err(|e| StoreError::Query(format!("COPY File: {e}")))?;
        Ok(())
    }

    pub fn batch_insert_repo_file_edges(&self, edges: &[(&str, &str)]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_repo_file_edges_on(&conn, edges)
    }

    /// Insert repo-file edges using an externally-provided connection.
    pub fn batch_insert_repo_file_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (r:Repo {uid: $repo}), (f:File {uid: $file}) \
                 CREATE (r)-[:REPO_HAS_FILE]->(f)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (repo_uid, file_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("repo", lbug::Value::String(repo_uid.to_string())),
                    ("file", lbug::Value::String(file_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_file_symbol_edges(&self, edges: &[(&str, &str)]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_file_symbol_edges_on(&conn, edges)
    }

    /// Insert file-symbol edges using an externally-provided connection.
    pub fn batch_insert_file_symbol_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        if edges.is_empty() {
            return Ok(());
        }
        let tmp_dir =
            tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
        let csv_path = tmp_dir.path().join("file_has_symbol.csv");
        write_edge_pair_csv(edges, &csv_path)?;
        let csv_str = csv_path.display().to_string().replace('\\', "/");
        conn.query(&format!(
            "COPY FILE_HAS_SYMBOL FROM '{csv_str}' {COPY_CSV_OPTS}"
        ))
        .map_err(|e| StoreError::Query(format!("COPY FILE_HAS_SYMBOL: {e}")))?;
        Ok(())
    }

    pub fn insert_repo_file_edge(&self, repo_uid: &str, file_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::insert_repo_file_edge_on(&conn, repo_uid, file_uid)
    }

    /// Insert a single repo-file edge using an externally-provided connection.
    pub fn insert_repo_file_edge_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (r:Repo {uid: $repo}), (f:File {uid: $file}) \
             CREATE (r)-[:REPO_HAS_FILE]->(f)",
            vec![
                ("repo", lbug::Value::String(repo_uid.to_string())),
                ("file", lbug::Value::String(file_uid.to_string())),
            ],
        )
    }

    pub fn insert_file_symbol_edge(
        &self,
        file_uid: &str,
        symbol_uid: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (f:File {uid: $file}), (s:Symbol {uid: $sym}) \
             CREATE (f)-[:FILE_HAS_SYMBOL]->(s)",
            vec![
                ("file", lbug::Value::String(file_uid.to_string())),
                ("sym", lbug::Value::String(symbol_uid.to_string())),
            ],
        )
    }

    pub fn insert_service_symbol_edge(
        &self,
        service_uid: &str,
        symbol_uid: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (svc:Service {uid: $svc}), (sym:Symbol {uid: $sym}) \
             CREATE (svc)-[:SERVICE_HAS_SYMBOL]->(sym)",
            vec![
                ("svc", lbug::Value::String(service_uid.to_string())),
                ("sym", lbug::Value::String(symbol_uid.to_string())),
            ],
        )
    }

    pub fn batch_insert_service_symbol_edges(
        &self,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_service_symbol_edges_on(&conn, edges)
    }

    /// Insert service-symbol edges using an externally-provided connection.
    pub fn batch_insert_service_symbol_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        if edges.is_empty() {
            return Ok(());
        }
        let tmp_dir =
            tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
        let csv_path = tmp_dir.path().join("service_has_symbol.csv");
        write_edge_pair_csv(edges, &csv_path)?;
        let csv_str = csv_path.display().to_string().replace('\\', "/");
        conn.query(&format!(
            "COPY SERVICE_HAS_SYMBOL FROM '{csv_str}' {COPY_CSV_OPTS}"
        ))
        .map_err(|e| StoreError::Query(format!("COPY SERVICE_HAS_SYMBOL: {e}")))?;
        Ok(())
    }

    pub fn insert_edge(&self, edge: &ResolvedEdge) -> Result<(), StoreError> {
        let conn = self.conn()?;
        self.insert_edge_with_conn(&conn, edge)
    }

    pub(crate) fn insert_edge_with_conn(
        &self,
        conn: &crate::db::StoreConnection<'_>,
        edge: &ResolvedEdge,
    ) -> Result<(), StoreError> {
        let src = edge.source_uid.clone();
        let tgt = edge.target_uid.clone();
        let conf = edge.confidence as f64;
        let evidence_json = if edge.evidence.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&edge.evidence).unwrap_or_default()
        };

        match edge.edge_type {
            EdgeType::Calls
            | EdgeType::Imports
            | EdgeType::Extends
            | EdgeType::Implements
            | EdgeType::Includes
            | EdgeType::Uses
            | EdgeType::Accesses
            | EdgeType::MemberOf => {
                let rel = edge.edge_type.rel_table_name();
                let q = format!(
                    "MATCH (a:Symbol {{uid: $src}}), (b:Symbol {{uid: $tgt}}) \
                     CREATE (a)-[:{rel} {{confidence: $conf, evidence: $ev}}]->(b)"
                );
                exec_params(
                    conn,
                    &q,
                    vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ],
                )
            }
            EdgeType::Contains => Err(StoreError::Query(
                "Use insert_repo_file_edge / insert_file_symbol_edge for CONTAINS edges"
                    .to_string(),
            )),
            EdgeType::CrossRepoLink => {
                let link_type = edge
                    .link_type
                    .map(|lt| format!("{lt:?}"))
                    .unwrap_or_default();
                exec_params(
                    conn,
                    "MATCH (a:Symbol {uid: $src}), (b:Symbol {uid: $tgt}) \
                     CREATE (a)-[:CROSS_REPO_LINK {confidence: $conf, link_type: $lt, evidence: $ev}]->(b)",
                    vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("lt", lbug::Value::String(link_type)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ],
                )
            }
            EdgeType::ImplementsContract => exec_params(
                conn,
                "MATCH (a:Symbol {uid: $src}), (b:Contract {uid: $tgt}) \
                 CREATE (a)-[:IMPLEMENTS_CONTRACT {confidence: $conf, evidence: $ev}]->(b)",
                vec![
                    ("src", lbug::Value::String(src)),
                    ("tgt", lbug::Value::String(tgt)),
                    ("conf", lbug::Value::Double(conf)),
                    ("ev", lbug::Value::String(evidence_json)),
                ],
            ),
            EdgeType::Supersedes
            | EdgeType::DependsOn
            | EdgeType::CausedBy
            | EdgeType::RelatesTo => {
                // F11 typed Note→Note relationships.
                let rel = edge.edge_type.rel_table_name();
                let q = format!(
                    "MATCH (a:Note {{uid: $src}}), (b:Note {{uid: $tgt}}) \
                     CREATE (a)-[:{rel} {{confidence: $conf, evidence: $ev}}]->(b)"
                );
                exec_params(
                    conn,
                    &q,
                    vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ],
                )
            }
            EdgeType::ProjectIncludesSymbol
            | EdgeType::ProjectIncludesNote
            | EdgeType::ProjectHasComponent
            | EdgeType::ProjectHasParent => Err(StoreError::Query(
                "Use batch_insert_project_symbol_edges / batch_insert_project_note_edges / \
                 insert_project_component_edge / insert_project_parent_edge for Project edges"
                    .to_string(),
            )),
        }
    }

    /// Perform all bulk inserts for a full index in a single transaction.
    /// This avoids per-statement WAL flushes and provides a major speedup.
    pub fn bulk_index_write(
        &self,
        files: &[File],
        symbols: &[Symbol],
        repo_file_edges: &[(&str, &str)],
        file_symbol_edges: &[(&str, &str)],
        services: &[Service],
        service_symbol_edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        Self::bulk_index_write_on(
            &conn,
            files,
            symbols,
            repo_file_edges,
            file_symbol_edges,
            services,
            service_symbol_edges,
        )?;

        // Invalidate the regex scope for every repo this write touched.
        //
        // `bulk_reindex_write` has always done this; this sibling never did.
        // The consequence was not subtle: a plain `nestweaver index` over an
        // already-indexed repo left the regex scope acknowledged at its old
        // epoch, so `regex_search` kept serving the PREVIOUS candidate set —
        // missing every new symbol, and returning text from code that had been
        // deleted — until someone happened to run `index --force`.
        //
        // Marked here rather than inside `bulk_index_write_on`, because
        // `bulk_reindex_write` composes that function and then marks the scope
        // itself; doing it there would advance the epoch twice per reindex.
        //
        // Derived from the payload rather than taken as a parameter: this
        // signature has no repo, and a single write can legitimately span
        // several (cross-repo service edges). Deduplicated so a repo with
        // thousands of symbols is marked once.
        let mut marked: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for repo_uid in files
            .iter()
            .map(|file| file.repo_uid.as_str())
            .chain(symbols.iter().map(|symbol| symbol.repo_uid.as_str()))
            .chain(services.iter().map(|service| service.repo_uid.as_str()))
        {
            if !repo_uid.is_empty() && marked.insert(repo_uid) {
                Self::mark_regex_scope_dirty_on(&conn, repo_uid, false)?;
            }
        }

        self.commit_transaction(&conn)?;
        Ok(())
    }

    /// Like [`bulk_index_write`](Self::bulk_index_write) but operates on an
    /// existing connection/transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_index_write_on(
        conn: &crate::db::StoreConnection<'_>,
        files: &[File],
        symbols: &[Symbol],
        repo_file_edges: &[(&str, &str)],
        file_symbol_edges: &[(&str, &str)],
        services: &[Service],
        service_symbol_edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        // Insert file nodes.
        Self::batch_insert_files_on(conn, files)?;

        // Insert symbol nodes.
        Self::batch_insert_symbols_on(conn, symbols)?;

        // Insert REPO_HAS_FILE edges.
        Self::batch_insert_repo_file_edges_on(conn, repo_file_edges)?;

        // Insert FILE_HAS_SYMBOL edges.
        Self::batch_insert_file_symbol_edges_on(conn, file_symbol_edges)?;

        // Insert service nodes.
        if !services.is_empty() {
            let tmp_dir =
                tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
            let csv_path = tmp_dir.path().join("services.csv");
            write_services_csv(services, &csv_path)?;
            let csv_str = csv_path.display().to_string().replace('\\', "/");
            conn.query(&format!("COPY Service FROM '{csv_str}' {COPY_CSV_OPTS}"))
                .map_err(|e| StoreError::Query(format!("COPY Service: {e}")))?;
        }

        // Insert SERVICE_HAS_SYMBOL edges.
        Self::batch_insert_service_symbol_edges_on(conn, service_symbol_edges)?;

        Ok(())
    }

    /// Advance a regex scope's desired epoch in the caller's transaction.
    ///
    /// Bulk and incremental writers must use this variant so the graph
    /// mutation and its derived-index invalidation commit atomically.
    pub fn mark_regex_scope_dirty_on(
        conn: &crate::db::StoreConnection<'_>,
        scope_uid: &str,
        tombstone: bool,
    ) -> Result<u64, StoreError> {
        let mut read = conn
            .prepare(
                "MATCH (s:RegexScopeState {uid: $uid}) RETURN s.desired_epoch, \
                 s.acknowledged_epoch, s.candidate_count, s.candidate_digest",
            )
            .map_err(|error| StoreError::Query(format!("prepare regex scope state: {error}")))?;
        let mut rows = conn
            .execute(
                &mut read,
                vec![("uid", lbug::Value::String(scope_uid.to_string()))],
            )
            .map_err(|error| StoreError::Query(format!("read regex scope state: {error}")))?;
        let (desired, acknowledged, count, digest) =
            rows.next()
                .map_or((0_u64, 0_u64, 0_i64, String::new()), |row| {
                    let integer = |index: usize| match row.get(index) {
                        Some(lbug::Value::Int64(value)) => (*value).max(0) as u64,
                        _ => 0,
                    };
                    let digest = match row.get(3) {
                        Some(lbug::Value::String(value)) => value.clone(),
                        _ => String::new(),
                    };
                    (integer(0), integer(1), integer(2) as i64, digest)
                });
        let desired = desired.saturating_add(1).min(i64::MAX as u64);
        exec_params(
            conn,
            "MATCH (s:RegexScopeState {uid: $uid}) DETACH DELETE s",
            vec![("uid", lbug::Value::String(scope_uid.to_string()))],
        )?;
        exec_params(
            conn,
            "CREATE (:RegexScopeState {uid: $uid, desired_epoch: $desired, \
             acknowledged_epoch: $ack, candidate_count: $count, candidate_digest: $digest, \
             tombstone: $tombstone, last_error: ''})",
            vec![
                ("uid", lbug::Value::String(scope_uid.to_string())),
                ("desired", lbug::Value::Int64(desired as i64)),
                ("ack", lbug::Value::Int64(acknowledged as i64)),
                ("count", lbug::Value::Int64(count)),
                ("digest", lbug::Value::String(digest)),
                ("tombstone", lbug::Value::Bool(tombstone)),
            ],
        )?;
        exec_params(
            conn,
            "MATCH (o:RegexScopeOutbox {uid: $uid}) DETACH DELETE o",
            vec![("uid", lbug::Value::String(scope_uid.to_string()))],
        )?;
        exec_params(
            conn,
            "CREATE (:RegexScopeOutbox {uid: $uid, desired_epoch: $desired})",
            vec![
                ("uid", lbug::Value::String(scope_uid.to_string())),
                ("desired", lbug::Value::Int64(desired as i64)),
            ],
        )?;
        Ok(desired)
    }

    pub(crate) fn mark_regex_scope_dirty(
        &self,
        scope_uid: &str,
        tombstone: bool,
    ) -> Result<u64, StoreError> {
        let conn = self.begin_transaction()?;
        match Self::mark_regex_scope_dirty_on(&conn, scope_uid, tombstone) {
            Ok(epoch) => {
                self.commit_transaction(&conn)?;
                Ok(epoch)
            }
            Err(error) => {
                let _ = self.rollback_transaction(&conn);
                Err(error)
            }
        }
    }

    pub(crate) fn acknowledge_regex_scope(
        &self,
        scope_uid: &str,
        epoch: u64,
        candidate_count: usize,
        candidate_digest: &str,
    ) -> Result<RegexAck, StoreError> {
        let conn = self.begin_transaction()?;
        let result = (|| {
            let mut read = conn
                .prepare(
                    "MATCH (s:RegexScopeState {uid: $uid}) RETURN s.desired_epoch, s.tombstone",
                )
                .map_err(|error| {
                    StoreError::Query(format!("prepare regex acknowledgement: {error}"))
                })?;
            let mut rows = conn
                .execute(
                    &mut read,
                    vec![("uid", lbug::Value::String(scope_uid.to_string()))],
                )
                .map_err(|error| {
                    StoreError::Query(format!("read regex acknowledgement: {error}"))
                })?;
            let row = rows.next().ok_or_else(|| {
                StoreError::Query(format!("regex scope {scope_uid} has no desired epoch"))
            })?;
            let desired = match row.first() {
                Some(lbug::Value::Int64(value)) => (*value).max(0) as u64,
                _ => 0,
            };
            let tombstone = matches!(row.get(1), Some(lbug::Value::Bool(true)));
            if desired > epoch {
                // nw-655. Every advance of `desired_epoch` (including the
                // one that sets `tombstone`) is `mark_regex_scope_dirty_on`,
                // which re-queues the scope in the outbox in the same
                // transaction. So a newer epoch is queued work, not damage.
                return Ok(RegexAck::Superseded { desired });
            }
            if desired != epoch || tombstone {
                return Err(StoreError::Query(format!(
                    "regex scope {scope_uid} advanced while publishing epoch {epoch} (desired {desired})"
                )));
            }
            exec_params(
                &conn,
                "MATCH (s:RegexScopeState {uid: $uid}) DETACH DELETE s",
                vec![("uid", lbug::Value::String(scope_uid.to_string()))],
            )?;
            exec_params(
                &conn,
                "CREATE (:RegexScopeState {uid: $uid, desired_epoch: $epoch, \
                 acknowledged_epoch: $epoch, candidate_count: $count, candidate_digest: $digest, \
                 tombstone: false, last_error: ''})",
                vec![
                    ("uid", lbug::Value::String(scope_uid.to_string())),
                    (
                        "epoch",
                        lbug::Value::Int64(epoch.min(i64::MAX as u64) as i64),
                    ),
                    (
                        "count",
                        lbug::Value::Int64(candidate_count.min(i64::MAX as usize) as i64),
                    ),
                    ("digest", lbug::Value::String(candidate_digest.to_string())),
                ],
            )?;
            exec_params(
                &conn,
                "MATCH (o:RegexScopeOutbox {uid: $uid}) DETACH DELETE o",
                vec![("uid", lbug::Value::String(scope_uid.to_string()))],
            )?;
            Ok(RegexAck::Acknowledged)
        })();
        finish_regex_ack(self, &conn, result)
    }

    pub(crate) fn acknowledge_regex_tombstone(
        &self,
        scope_uid: &str,
        epoch: u64,
    ) -> Result<RegexAck, StoreError> {
        let conn = self.begin_transaction()?;
        let result = (|| {
            let mut read = conn
                .prepare(
                    "MATCH (s:RegexScopeState {uid: $uid}) RETURN s.desired_epoch, s.tombstone",
                )
                .map_err(|error| {
                    StoreError::Query(format!("prepare regex tombstone acknowledgement: {error}"))
                })?;
            let mut rows = conn
                .execute(
                    &mut read,
                    vec![("uid", lbug::Value::String(scope_uid.to_string()))],
                )
                .map_err(|error| {
                    StoreError::Query(format!("read regex tombstone acknowledgement: {error}"))
                })?;
            let row = rows.next().ok_or_else(|| {
                StoreError::Query(format!("regex scope {scope_uid} has no tombstone epoch"))
            })?;
            let desired = match row.first() {
                Some(lbug::Value::Int64(value)) => (*value).max(0) as u64,
                _ => 0,
            };
            let tombstone = matches!(row.get(1), Some(lbug::Value::Bool(true)));
            if desired > epoch {
                // nw-655, same reasoning as `acknowledge_regex_scope`: a
                // re-activation re-queued the scope; the next pass owns it.
                return Ok(RegexAck::Superseded { desired });
            }
            if desired != epoch || !tombstone {
                return Err(StoreError::Query(format!(
                    "regex tombstone {scope_uid} advanced while retiring epoch {epoch} (desired {desired}, tombstone {tombstone})"
                )));
            }
            exec_params(
                &conn,
                "MATCH (s:RegexScopeState {uid: $uid}) DETACH DELETE s",
                vec![("uid", lbug::Value::String(scope_uid.to_string()))],
            )?;
            exec_params(
                &conn,
                "CREATE (:RegexScopeState {uid: $uid, desired_epoch: $epoch, \
                 acknowledged_epoch: $epoch, candidate_count: 0, candidate_digest: '', \
                 tombstone: true, last_error: ''})",
                vec![
                    ("uid", lbug::Value::String(scope_uid.to_string())),
                    (
                        "epoch",
                        lbug::Value::Int64(epoch.min(i64::MAX as u64) as i64),
                    ),
                ],
            )?;
            exec_params(
                &conn,
                "MATCH (o:RegexScopeOutbox {uid: $uid}) DETACH DELETE o",
                vec![("uid", lbug::Value::String(scope_uid.to_string()))],
            )?;
            Ok(RegexAck::Acknowledged)
        })();
        finish_regex_ack(self, &conn, result)
    }

    fn validate_strategy_replacement(
        &self,
        strategy: &RepoStrategyReplacement,
        target_repo: &str,
        target_vault: Option<&Vault>,
    ) -> Result<(), StoreError> {
        let repo = &strategy.repo;
        let expected_vault = vault_uid(&repo.instance_id, &strategy.bare_root);
        if repo.uid != repo_uid(&repo.instance_id, &repo.url)
            || target_repo != repo.uid
            || strategy.to_vault != target_vault.is_some()
            || strategy.policy.starts_with("vault:") != strategy.to_vault
            || target_vault.is_some_and(|vault| {
                vault.uid != expected_vault
                    || vault.root_path != strategy.bare_root
                    || nestweaver_schema::repo_url::normalized_repo_key(&vault.name)
                        != nestweaver_schema::repo_url::normalized_repo_key(&repo.url)
                    || vault.instance_id != repo.instance_id
            })
        {
            return Err(StoreError::Query(
                "strategy replacement identity mismatch".into(),
            ));
        }
        // Both opposite cleanup and destination replacement may delete this
        // root's incumbent vault. Validate its owner before either transaction.
        if strategy.to_vault || strategy.remove_opposite {
            match self.lookup_vault(&expected_vault) {
                Ok(vault) => {
                    if nestweaver_schema::repo_url::normalized_repo_key(&vault.name)
                        != nestweaver_schema::repo_url::normalized_repo_key(&repo.url)
                        || vault.instance_id != repo.instance_id
                        || vault.root_path != strategy.bare_root
                    {
                        return Err(StoreError::Query(
                            "incumbent vault belongs to another repository".into(),
                        ));
                    }
                }
                Err(StoreError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn clean_strategy_replacement_on(
        conn: &crate::db::StoreConnection<'_>,
        strategy: &RepoStrategyReplacement,
    ) -> Result<(), StoreError> {
        if strategy.remove_opposite {
            if strategy.to_vault {
                Self::bulk_delete_repo_files_and_symbols_on(conn, &strategy.repo.uid)?;
                Self::clear_repo_derived_nodes_on(conn, &strategy.repo.uid)?;
            } else {
                Self::delete_vault_cascade_on(
                    conn,
                    &vault_uid(&strategy.repo.instance_id, &strategy.bare_root),
                )?;
            }
            #[cfg(test)]
            if FAIL_STRATEGY_AFTER_CLEANUP.with(|fail| fail.replace(false)) {
                return Err(StoreError::Query(
                    "injected failure after strategy cleanup".into(),
                ));
            }
        }
        Ok(())
    }

    /// Atomically delete old repo data and insert the replacement in a single
    /// transaction. This prevents concurrent readers from seeing an empty repo
    /// between the delete and the insert (the concurrency bug where the
    /// `write_mutex` serialises writes but does not block reads).
    ///
    /// `resolved_edges` (CALLS, IMPORTS, MEMBER_OF, CROSS_REPO_LINK, …) must
    /// be computed before this call and committed here. `DETACH DELETE` of
    /// the incumbent symbols otherwise publishes a committed graph that has
    /// every symbol and zero callers until a later `batch_insert_edges`.
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_reindex_write(
        &self,
        repo_uid: &str,
        files: &[File],
        symbols: &[Symbol],
        repo_file_edges: &[(&str, &str)],
        file_symbol_edges: &[(&str, &str)],
        services: &[Service],
        service_symbol_edges: &[(&str, &str)],
        resolved_edges: &[ResolvedEdge],
    ) -> Result<(usize, usize, Vec<String>), StoreError> {
        self.bulk_reindex_write_with_strategy(
            repo_uid,
            files,
            symbols,
            repo_file_edges,
            file_symbol_edges,
            services,
            service_symbol_edges,
            resolved_edges,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bulk_reindex_write_with_strategy(
        &self,
        repo_uid: &str,
        files: &[File],
        symbols: &[Symbol],
        repo_file_edges: &[(&str, &str)],
        file_symbol_edges: &[(&str, &str)],
        services: &[Service],
        service_symbol_edges: &[(&str, &str)],
        resolved_edges: &[ResolvedEdge],
        strategy: Option<&RepoStrategyReplacement>,
    ) -> Result<(usize, usize, Vec<String>), StoreError> {
        self.bulk_reindex_write_with_strategy_and_provenance(
            repo_uid,
            files,
            symbols,
            repo_file_edges,
            file_symbol_edges,
            services,
            service_symbol_edges,
            resolved_edges,
            strategy,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bulk_reindex_write_with_strategy_and_provenance(
        &self,
        repo_uid: &str,
        files: &[File],
        symbols: &[Symbol],
        repo_file_edges: &[(&str, &str)],
        file_symbol_edges: &[(&str, &str)],
        services: &[Service],
        service_symbol_edges: &[(&str, &str)],
        resolved_edges: &[ResolvedEdge],
        strategy: Option<&RepoStrategyReplacement>,
        provenance: Option<&str>,
    ) -> Result<(usize, usize, Vec<String>), StoreError> {
        Self::validate_repo_replacement_input(
            repo_uid,
            files,
            symbols,
            repo_file_edges,
            file_symbol_edges,
            services,
            service_symbol_edges,
        )?;
        if let Some(strategy) = strategy {
            self.validate_strategy_replacement(strategy, repo_uid, None)?;
        }
        let repo_exists = strategy
            .map(|strategy| self.lookup_repo(&strategy.repo.uid))
            .transpose()?
            .flatten()
            .is_some();
        let conn = self.begin_transaction()?;
        if let Some(strategy) = strategy {
            Self::clean_strategy_replacement_on(&conn, strategy)?;
        }

        // Delete old data within the transaction.
        let (file_count, symbol_count, deleted_symbol_uids) =
            Self::bulk_delete_repo_files_and_symbols_on(&conn, repo_uid)?;
        Self::clear_repo_derived_nodes_on(&conn, repo_uid)?;

        // Insert replacement data in the same transaction.
        Self::bulk_index_write_on(
            &conn,
            files,
            symbols,
            repo_file_edges,
            file_symbol_edges,
            services,
            service_symbol_edges,
        )?;
        Self::batch_insert_edges_on(&conn, resolved_edges)?;

        Self::mark_regex_scope_dirty_on(&conn, repo_uid, false)?;
        Self::set_repo_directory_provenance_on(&conn, repo_uid, provenance)?;

        if let Some(strategy) = strategy {
            if repo_exists {
                Self::update_repo_sha_on(&conn, &strategy.repo.uid, &strategy.repo.indexed_sha)?;
            } else {
                Self::insert_repo_on(&conn, &strategy.repo)?;
            }
            Self::set_repo_index_policy_on(&conn, &strategy.repo.uid, &strategy.policy)?;
        }
        self.commit_transaction(&conn)?;
        Ok((file_count, symbol_count, deleted_symbol_uids))
    }

    /// Validate the new nodes and structural edges for a repository delta
    /// before modifying any previous rows.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_repo_replacement_input(
        repo_uid: &str,
        files: &[File],
        symbols: &[Symbol],
        repo_file_edges: &[(&str, &str)],
        file_symbol_edges: &[(&str, &str)],
        services: &[Service],
        service_symbol_edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let file_uids = unique_uid_set("File", files.iter().map(|file| file.uid.as_str()))?;
        let symbol_uids =
            unique_uid_set("Symbol", symbols.iter().map(|symbol| symbol.uid.as_str()))?;
        let service_uids = unique_uid_set(
            "Service",
            services.iter().map(|service| service.uid.as_str()),
        )?;
        for file in files {
            if file.repo_uid != repo_uid {
                return Err(StoreError::Query(format!(
                    "File {} belongs to {}, expected {repo_uid}",
                    file.uid, file.repo_uid
                )));
            }
        }
        for symbol in symbols {
            if symbol.repo_uid != repo_uid {
                return Err(StoreError::Query(format!(
                    "Symbol {} belongs to {}, expected {repo_uid}",
                    symbol.uid, symbol.repo_uid
                )));
            }
        }
        for service in services {
            if service.repo_uid != repo_uid {
                return Err(StoreError::Query(format!(
                    "Service {} belongs to {}, expected {repo_uid}",
                    service.uid, service.repo_uid
                )));
            }
        }
        for (source, target) in repo_file_edges {
            if *source != repo_uid || !file_uids.contains(*target) {
                return Err(StoreError::Query(format!(
                    "REPO_HAS_FILE endpoint is outside replacement input: {source} -> {target}"
                )));
            }
        }
        for (source, target) in file_symbol_edges {
            if !file_uids.contains(*source) || !symbol_uids.contains(*target) {
                return Err(StoreError::Query(format!(
                    "FILE_HAS_SYMBOL endpoint is outside replacement input: {source} -> {target}"
                )));
            }
        }
        for (source, target) in service_symbol_edges {
            if !service_uids.contains(*source) || !symbol_uids.contains(*target) {
                return Err(StoreError::Query(format!(
                    "SERVICE_HAS_SYMBOL endpoint is outside replacement input: {source} -> {target}"
                )));
            }
        }
        Ok(())
    }

    /// Wrap all markdown vault inserts in a single transaction.
    ///
    /// Accepts the full set of data produced by `index_into_store` (notes,
    /// headings, sections, structural edges, tags, and cross-reference edges)
    /// and writes everything atomically, avoiding per-statement WAL flushes.
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_vault_write(
        &self,
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        Self::bulk_vault_write_on(
            &conn,
            notes,
            headings,
            sections,
            vault_note_edges,
            note_heading_edges,
            note_section_edges,
            heading_section_edges,
            heading_parent_edges,
            tags,
            note_tag_edges,
            section_tag_edges,
            wikilink_to_note_edges,
            wikilink_to_heading_edges,
        )?;
        self.commit_transaction(&conn)?;
        Ok(())
    }

    /// Write all vault nodes and edges on an externally-provided transaction
    /// connection, without opening or committing a transaction of its own.
    /// This lets the caller fold the writes into a larger transaction (e.g.
    /// [`Self::bulk_vault_reindex_write`], which pairs it with the cascade
    /// delete so the two are atomic for concurrent readers).
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_vault_write_on(
        conn: &crate::db::StoreConnection<'_>,
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        // Insert node tables first so edge MATCH clauses find their endpoints.
        Self::batch_insert_notes_on(conn, notes)?;
        Self::batch_insert_headings_on(conn, headings)?;
        Self::batch_insert_sections_on(conn, sections)?;

        // Structural containment edges.
        Self::batch_insert_vault_note_edges_on(conn, vault_note_edges)?;
        Self::batch_insert_note_heading_edges_on(conn, note_heading_edges)?;
        Self::batch_insert_note_section_edges_on(conn, note_section_edges)?;
        Self::batch_insert_heading_section_edges_on(conn, heading_section_edges)?;
        Self::batch_insert_heading_parent_edges_on(conn, heading_parent_edges)?;

        // Tags (nodes + edges). Tags may already exist from a previous index
        // run; the caller is responsible for deduplicating `tags` by uid before
        // passing them in.
        Self::batch_insert_tags_on(conn, tags)?;
        Self::batch_insert_note_tag_edges_on(conn, note_tag_edges)?;
        Self::batch_insert_section_tag_edges_on(conn, section_tag_edges)?;

        // Cross-reference wikilink edges.
        Self::batch_insert_wikilink_to_note_edges_on(conn, wikilink_to_note_edges)?;
        Self::batch_insert_wikilink_to_heading_edges_on(conn, wikilink_to_heading_edges)?;

        Ok(())
    }

    /// Atomically cascade-delete a vault's old data and insert the replacement
    /// in a SINGLE transaction. This prevents concurrent readers from seeing an
    /// empty vault between the delete and the insert — the vault-side analogue
    /// of [`Self::bulk_reindex_write`] for code repos.
    ///
    /// When `vault_existed` is true the old vault is cascade-deleted first
    /// (in the same transaction); otherwise the delete is skipped. The Vault
    /// node is then (re-)created and all nodes/edges written. Because delete,
    /// vault upsert, and inserts share one transaction, a reader always
    /// observes either the complete old vault or the complete new vault — never
    /// the empty intermediate — and any mid-write failure rolls the delete back
    /// so the old vault survives intact. Returns the number of notes deleted.
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_vault_reindex_write(
        &self,
        vault: &Vault,
        vault_existed: bool,
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<usize, StoreError> {
        self.bulk_vault_reindex_write_with_strategy(
            vault,
            vault_existed,
            notes,
            headings,
            sections,
            vault_note_edges,
            note_heading_edges,
            note_section_edges,
            heading_section_edges,
            heading_parent_edges,
            tags,
            note_tag_edges,
            section_tag_edges,
            wikilink_to_note_edges,
            wikilink_to_heading_edges,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bulk_vault_reindex_write_with_strategy(
        &self,
        vault: &Vault,
        vault_existed: bool,
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
        strategy: Option<&RepoStrategyReplacement>,
    ) -> Result<usize, StoreError> {
        refuse_control_chars_in_source_name("vault", &vault.name)?;
        Self::validate_bulk_vault_reindex_input(
            vault,
            notes,
            headings,
            sections,
            vault_note_edges,
            note_heading_edges,
            note_section_edges,
            heading_section_edges,
            heading_parent_edges,
            tags,
            note_tag_edges,
            section_tag_edges,
            wikilink_to_note_edges,
            wikilink_to_heading_edges,
        )?;
        // Project membership is derived outside the vault hierarchy, but the
        // authoritative vault replacement DETACH-deletes every old Note.
        // Preserve membership for stable note UIDs that survive the refresh;
        // truly removed notes intentionally lose their project edges.
        let replacement_uids: std::collections::HashSet<&str> =
            notes.iter().map(|note| note.uid.as_str()).collect();
        let mut preserved_project_edges = Vec::new();
        if vault_existed {
            for project in self.list_projects()? {
                for note_uid in self.list_project_note_uids(&project.uid)? {
                    if replacement_uids.contains(note_uid.as_str()) {
                        preserved_project_edges.push((project.uid.clone(), note_uid));
                    }
                }
            }
        }
        let preserved_project_refs = preserved_project_edges
            .iter()
            .map(|(project, note)| (project.as_str(), note.as_str()))
            .collect::<Vec<_>>();
        if let Some(strategy) = strategy {
            self.validate_strategy_replacement(strategy, &strategy.repo.uid, Some(vault))?;
        }
        let repo_exists = strategy
            .map(|strategy| self.lookup_repo(&strategy.repo.uid))
            .transpose()?
            .flatten()
            .is_some();
        let conn = self.begin_transaction()?;
        if let Some(strategy) = strategy {
            Self::clean_strategy_replacement_on(&conn, strategy)?;
        }

        // Delete old vault data within the transaction (if it existed).
        let deleted = if vault_existed {
            Self::delete_vault_cascade_on(&conn, &vault.uid)?
        } else {
            0
        };

        // (Re-)create the Vault node before its edges MATCH it.
        exec_params(
            &conn,
            "CREATE (:Vault {uid: $uid, name: $name, root_path: $rp, instance_id: $iid})",
            vec![
                ("uid", lbug::Value::String(vault.uid.clone())),
                ("name", lbug::Value::String(vault.name.clone())),
                ("rp", lbug::Value::String(vault.root_path.clone())),
                ("iid", lbug::Value::String(vault.instance_id.clone())),
            ],
        )?;

        // Insert replacement data in the same transaction.
        Self::bulk_vault_write_on(
            &conn,
            notes,
            headings,
            sections,
            vault_note_edges,
            note_heading_edges,
            note_section_edges,
            heading_section_edges,
            heading_parent_edges,
            tags,
            note_tag_edges,
            section_tag_edges,
            wikilink_to_note_edges,
            wikilink_to_heading_edges,
        )?;
        Self::batch_insert_project_note_edges_on(&conn, &preserved_project_refs)?;

        Self::mark_regex_scope_dirty_on(&conn, &vault.uid, false)?;

        if let Some(strategy) = strategy {
            if repo_exists {
                Self::update_repo_sha_on(&conn, &strategy.repo.uid, &strategy.repo.indexed_sha)?;
            } else {
                Self::insert_repo_on(&conn, &strategy.repo)?;
            }
            Self::set_repo_index_policy_on(&conn, &strategy.repo.uid, &strategy.policy)?;
        }
        self.commit_transaction(&conn)?;
        Ok(deleted)
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_bulk_vault_reindex_input(
        vault: &Vault,
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        let note_uids = unique_uid_set("Note", notes.iter().map(|note| note.uid.as_str()))?;
        let heading_uids = unique_uid_set(
            "Heading",
            headings.iter().map(|heading| heading.uid.as_str()),
        )?;
        let section_uids = unique_uid_set(
            "Section",
            sections.iter().map(|section| section.uid.as_str()),
        )?;
        let tag_uids = unique_uid_set("Tag", tags.iter().map(|tag| tag.uid.as_str()))?;
        for note in notes {
            if note.vault_uid != vault.uid {
                return Err(StoreError::Query(format!(
                    "Note {} belongs to {}, expected {}",
                    note.uid, note.vault_uid, vault.uid
                )));
            }
        }
        for heading in headings {
            if !note_uids.contains(heading.note_uid.as_str()) {
                return Err(StoreError::Query(format!(
                    "Heading {} references Note {} outside replacement input",
                    heading.uid, heading.note_uid
                )));
            }
        }
        for section in sections {
            if !note_uids.contains(section.note_uid.as_str())
                || section
                    .heading_uid
                    .as_deref()
                    .is_some_and(|uid| !heading_uids.contains(uid))
            {
                return Err(StoreError::Query(format!(
                    "Section {} references an endpoint outside replacement input",
                    section.uid
                )));
            }
        }
        for (source, target) in vault_note_edges {
            if *source != vault.uid || !note_uids.contains(*target) {
                return Err(StoreError::Query(format!(
                    "VAULT_HAS_NOTE endpoint is outside replacement input: {source} -> {target}"
                )));
            }
        }
        validate_edge_pairs(
            "NOTE_HAS_HEADING",
            note_heading_edges,
            &note_uids,
            &heading_uids,
        )?;
        validate_edge_pairs(
            "NOTE_HAS_SECTION",
            note_section_edges,
            &note_uids,
            &section_uids,
        )?;
        validate_edge_pairs(
            "HEADING_HAS_SECTION",
            heading_section_edges,
            &heading_uids,
            &section_uids,
        )?;
        validate_edge_pairs(
            "HEADING_PARENT",
            heading_parent_edges,
            &heading_uids,
            &heading_uids,
        )?;
        validate_edge_pairs("NOTE_TAGGED_WITH", note_tag_edges, &note_uids, &tag_uids)?;
        validate_edge_pairs(
            "SECTION_TAGGED_WITH",
            section_tag_edges,
            &section_uids,
            &tag_uids,
        )?;
        for (source, _, _, _, _) in wikilink_to_note_edges {
            if !section_uids.contains(*source) {
                return Err(StoreError::Query(format!(
                    "WIKILINK_TO_NOTE source Section is outside replacement input: {source}"
                )));
            }
        }
        for (source, _, _, _, _) in wikilink_to_heading_edges {
            if !section_uids.contains(*source) {
                return Err(StoreError::Query(format!(
                    "WIKILINK_TO_HEADING source Section is outside replacement input: {source}"
                )));
            }
        }
        Ok(())
    }

    /// Replace every name-inferred cross-repo link (evidence kinds
    /// `cross_repo_name_match` / `cross_repo_name_import_corroborated`) with
    /// `edges`, in one transaction. A whole-graph pass that infers them after
    /// every repository is indexed uses this, so the result does not depend
    /// on the order repositories were indexed in. Other CROSS_REPO_LINK edges
    /// are left alone.
    pub fn replace_inferred_cross_repo_links(
        &self,
        edges: &[ResolvedEdge],
    ) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let result = exec_params(
            &conn,
            "MATCH (:Symbol)-[r:CROSS_REPO_LINK]->(:Symbol) \
             WHERE r.evidence CONTAINS 'cross_repo_name_' DELETE r",
            vec![],
        )
        .and_then(|()| Self::batch_insert_edges_on(&conn, edges));
        match result {
            Ok(()) => self.commit_transaction(&conn),
            Err(error) => {
                let _ = self.rollback_transaction(&conn);
                Err(error)
            }
        }
    }

    pub fn batch_insert_edges(&self, edges: &[ResolvedEdge]) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        Self::batch_insert_edges_on(&conn, edges)?;
        self.commit_transaction(&conn)?;
        Ok(())
    }

    /// Insert resolved edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[ResolvedEdge],
    ) -> Result<(), StoreError> {
        if edges.len() >= RESOLVED_EDGE_BATCH_THRESHOLD
            && edges.iter().all(|edge| edge.confidence.is_finite())
        {
            return batch_resolved_edges_on(conn, edges);
        }
        Self::batch_insert_edges_prepared_on(conn, edges)
    }

    fn batch_insert_edges_prepared_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[ResolvedEdge],
    ) -> Result<(), StoreError> {
        // Group edges by their SQL query string so we prepare each statement only once.
        use std::collections::HashMap;

        // Collect (query_string, params) pairs grouped by query.
        let mut groups: HashMap<String, Vec<Vec<(&str, lbug::Value)>>> = HashMap::new();

        for edge in edges {
            let src = edge.source_uid.clone();
            let tgt = edge.target_uid.clone();
            let conf = edge.confidence as f64;
            let evidence_json = if edge.evidence.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&edge.evidence).unwrap_or_default()
            };

            match edge.edge_type {
                EdgeType::Calls
                | EdgeType::Imports
                | EdgeType::Extends
                | EdgeType::Implements
                | EdgeType::Includes
                | EdgeType::Uses
                | EdgeType::Accesses
                | EdgeType::MemberOf => {
                    let rel = edge.edge_type.rel_table_name();
                    let key = format!(
                        "MATCH (a:Symbol {{uid: $src}}), (b:Symbol {{uid: $tgt}}) \
                         CREATE (a)-[:{rel} {{confidence: $conf, evidence: $ev}}]->(b)"
                    );
                    groups.entry(key).or_default().push(vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ]);
                }
                EdgeType::Contains => {
                    return Err(StoreError::Query(
                        "Use insert_repo_file_edge / insert_file_symbol_edge for CONTAINS edges"
                            .to_string(),
                    ));
                }
                EdgeType::CrossRepoLink => {
                    let link_type = edge
                        .link_type
                        .map(|lt| format!("{lt:?}"))
                        .unwrap_or_default();
                    let key = "MATCH (a:Symbol {uid: $src}), (b:Symbol {uid: $tgt}) \
                               CREATE (a)-[:CROSS_REPO_LINK {confidence: $conf, link_type: $lt, evidence: $ev}]->(b)"
                        .to_string();
                    groups.entry(key).or_default().push(vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("lt", lbug::Value::String(link_type)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ]);
                }
                EdgeType::ImplementsContract => {
                    let key = "MATCH (a:Symbol {uid: $src}), (b:Contract {uid: $tgt}) \
                               CREATE (a)-[:IMPLEMENTS_CONTRACT {confidence: $conf, evidence: $ev}]->(b)"
                        .to_string();
                    groups.entry(key).or_default().push(vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ]);
                }
                EdgeType::Supersedes
                | EdgeType::DependsOn
                | EdgeType::CausedBy
                | EdgeType::RelatesTo => {
                    // F11 typed Note→Note relationships.
                    let rel = edge.edge_type.rel_table_name();
                    let key = format!(
                        "MATCH (a:Note {{uid: $src}}), (b:Note {{uid: $tgt}}) \
                         CREATE (a)-[:{rel} {{confidence: $conf, evidence: $ev}}]->(b)"
                    );
                    groups.entry(key).or_default().push(vec![
                        ("src", lbug::Value::String(src)),
                        ("tgt", lbug::Value::String(tgt)),
                        ("conf", lbug::Value::Double(conf)),
                        ("ev", lbug::Value::String(evidence_json)),
                    ]);
                }
                EdgeType::ProjectIncludesSymbol
                | EdgeType::ProjectIncludesNote
                | EdgeType::ProjectHasComponent
                | EdgeType::ProjectHasParent => {
                    return Err(StoreError::Query(
                        "Use batch_insert_project_symbol_edges / batch_insert_project_note_edges / \
                         insert_project_component_edge / insert_project_parent_edge for Project edges"
                            .to_string(),
                    ));
                }
            }
        }

        for (query, param_sets) in &groups {
            let mut stmt = conn
                .prepare(query)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            for params in param_sets {
                conn.execute(&mut stmt, params.clone())
                    .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            }
        }
        Ok(())
    }

    // ── Brain extension: markdown node inserts ──────────────────────────────

    pub fn insert_vault(&self, vault: &Vault) -> Result<(), StoreError> {
        let conn = self.conn()?;
        refuse_control_chars_in_source_name("vault", &vault.name)?;
        exec_params(
            &conn,
            "CREATE (:Vault {uid: $uid, name: $name, root_path: $rp, instance_id: $iid})",
            vec![
                ("uid", lbug::Value::String(vault.uid.clone())),
                ("name", lbug::Value::String(vault.name.clone())),
                ("rp", lbug::Value::String(vault.root_path.clone())),
                ("iid", lbug::Value::String(vault.instance_id.clone())),
            ],
        )
    }

    pub fn upsert_vault(&self, vault: &Vault) -> Result<(), StoreError> {
        let conn = self.conn()?;
        // Updating metadata must retain containment and other incident edges.
        // Watcher startup calls this for vaults that are already indexed.
        refuse_control_chars_in_source_name("vault", &vault.name)?;
        exec_params(
            &conn,
            "MERGE (v:Vault {uid: $uid}) \
             SET v.name = $name, v.root_path = $rp, v.instance_id = $iid",
            vec![
                ("uid", lbug::Value::String(vault.uid.clone())),
                ("name", lbug::Value::String(vault.name.clone())),
                ("rp", lbug::Value::String(vault.root_path.clone())),
                ("iid", lbug::Value::String(vault.instance_id.clone())),
            ],
        )
    }

    pub fn insert_note(&self, note: &Note) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let result = (|| {
            exec_params(
                &conn,
                "CREATE (:Note {uid: $uid, vault_uid: $vid, file_path: $fp, title: $title, \
             note_kind: $nk, word_count: $wc, content_hash: $hash, frontmatter: $fm, \
             frontmatter_raw: $fmr, created_at: $ca, modified_at: $ma, pagerank_score: $pr})",
                vec![
                    ("uid", lbug::Value::String(note.uid.clone())),
                    ("vid", lbug::Value::String(note.vault_uid.clone())),
                    ("fp", lbug::Value::String(note.file_path.clone())),
                    ("title", lbug::Value::String(note.title.clone())),
                    ("nk", lbug::Value::String(note.note_kind.to_string())),
                    ("wc", lbug::Value::Int64(note.word_count as i64)),
                    ("hash", lbug::Value::String(note.content_hash.clone())),
                    (
                        "fm",
                        lbug::Value::String(note.frontmatter.clone().unwrap_or_default()),
                    ),
                    (
                        "fmr",
                        lbug::Value::String(note.frontmatter_raw.clone().unwrap_or_default()),
                    ),
                    (
                        "ca",
                        lbug::Value::String(note.created_at.clone().unwrap_or_default()),
                    ),
                    (
                        "ma",
                        lbug::Value::String(note.modified_at.clone().unwrap_or_default()),
                    ),
                    (
                        "pr",
                        lbug::Value::Double(note.pagerank_score.unwrap_or(0.0)),
                    ),
                ],
            )?;
            Self::mark_regex_scope_dirty_on(&conn, &note.vault_uid, false)?;
            Ok(())
        })();
        match result {
            Ok(()) => self.commit_transaction(&conn),
            Err(error) => {
                let _ = self.rollback_transaction(&conn);
                Err(error)
            }
        }
    }

    pub fn batch_insert_notes(&self, notes: &[Note]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_notes_on(&conn, notes)
    }

    // Shared serialization for strict CREATE and incremental retained-row SET.
    fn notes_fields(note: &Note) -> Vec<(&'static str, lbug::Value)> {
        vec![
            ("uid", lbug::Value::String(note.uid.clone())),
            ("vid", lbug::Value::String(note.vault_uid.clone())),
            ("fp", lbug::Value::String(note.file_path.clone())),
            ("title", lbug::Value::String(note.title.clone())),
            ("nk", lbug::Value::String(note.note_kind.to_string())),
            ("wc", lbug::Value::Int64(note.word_count as i64)),
            ("hash", lbug::Value::String(note.content_hash.clone())),
            (
                "fm",
                lbug::Value::String(note.frontmatter.clone().unwrap_or_default()),
            ),
            (
                "fmr",
                lbug::Value::String(note.frontmatter_raw.clone().unwrap_or_default()),
            ),
            (
                "ca",
                lbug::Value::String(note.created_at.clone().unwrap_or_default()),
            ),
            (
                "ma",
                lbug::Value::String(note.modified_at.clone().unwrap_or_default()),
            ),
            (
                "pr",
                lbug::Value::Double(note.pagerank_score.unwrap_or(0.0)),
            ),
        ]
    }

    fn notes_statement(retain: bool) -> String {
        let fields = "uid: $uid, vault_uid: $vid, file_path: $fp, title: $title, note_kind: $nk, word_count: $wc, content_hash: $hash, frontmatter: $fm, frontmatter_raw: $fmr, created_at: $ca, modified_at: $ma, pagerank_score: $pr";
        if retain {
            let updates = fields
                .split(',')
                .filter_map(|field| {
                    let (property, parameter) =
                        field.trim().split_once(':').expect("static field mapping");
                    (property != "uid").then(|| format!("n.{property} = {}", parameter.trim()))
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("MATCH (n:Note {{uid: $uid}}) SET {updates}")
        } else {
            format!("CREATE (:Note {{{fields}}})")
        }
    }

    pub fn batch_insert_notes_on(
        conn: &crate::db::StoreConnection<'_>,
        notes: &[Note],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(&Self::notes_statement(false))
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for note in notes {
            conn.execute(&mut stmt, Self::notes_fields(note))
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn insert_vault_note_edge(
        &self,
        vault_uid: &str,
        note_uid: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (v:Vault {uid: $vid}), (n:Note {uid: $nid}) \
             CREATE (v)-[:VAULT_HAS_NOTE]->(n)",
            vec![
                ("vid", lbug::Value::String(vault_uid.to_string())),
                ("nid", lbug::Value::String(note_uid.to_string())),
            ],
        )
    }

    pub fn batch_insert_vault_note_edges(&self, edges: &[(&str, &str)]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_vault_note_edges_on(&conn, edges)
    }

    /// Insert vault-note edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_vault_note_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (v:Vault {uid: $vid}), (n:Note {uid: $nid}) \
                 CREATE (v)-[:VAULT_HAS_NOTE]->(n)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (vault_uid, note_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("vid", lbug::Value::String(vault_uid.to_string())),
                    ("nid", lbug::Value::String(note_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    // ── Brain extension: Heading and Section inserts ────────────────────────

    pub fn insert_heading(&self, heading: &Heading) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "CREATE (:Heading {uid: $uid, note_uid: $nid, level: $lvl, text: $text, \
             slug: $slug, start_line: $sl, end_line: $el, content_hash: $hash})",
            vec![
                ("uid", lbug::Value::String(heading.uid.clone())),
                ("nid", lbug::Value::String(heading.note_uid.clone())),
                ("lvl", lbug::Value::Int64(heading.level as i64)),
                ("text", lbug::Value::String(heading.text.clone())),
                ("slug", lbug::Value::String(heading.slug.clone())),
                ("sl", lbug::Value::Int64(heading.start_line as i64)),
                ("el", lbug::Value::Int64(heading.end_line as i64)),
                ("hash", lbug::Value::String(heading.content_hash.clone())),
            ],
        )
    }

    pub fn batch_insert_headings(&self, headings: &[Heading]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_headings_on(&conn, headings)
    }

    /// Insert headings using an externally-provided connection (for transaction batching).
    pub fn batch_insert_headings_on(
        conn: &crate::db::StoreConnection<'_>,
        headings: &[Heading],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "CREATE (:Heading {uid: $uid, note_uid: $nid, level: $lvl, text: $text, \
                 slug: $slug, start_line: $sl, end_line: $el, content_hash: $hash})",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for h in headings {
            conn.execute(
                &mut stmt,
                vec![
                    ("uid", lbug::Value::String(h.uid.clone())),
                    ("nid", lbug::Value::String(h.note_uid.clone())),
                    ("lvl", lbug::Value::Int64(h.level as i64)),
                    ("text", lbug::Value::String(h.text.clone())),
                    ("slug", lbug::Value::String(h.slug.clone())),
                    ("sl", lbug::Value::Int64(h.start_line as i64)),
                    ("el", lbug::Value::Int64(h.end_line as i64)),
                    ("hash", lbug::Value::String(h.content_hash.clone())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn insert_section(&self, section: &Section) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let result = (|| {
            exec_params(
                &conn,
                "CREATE (:Section {uid: $uid, note_uid: $nid, heading_uid: $hid, \
             start_line: $sl, end_line: $el, text_hash: $th, text_content: $tc, \
             word_count: $wc, pagerank_score: $pr})",
                vec![
                    ("uid", lbug::Value::String(section.uid.clone())),
                    ("nid", lbug::Value::String(section.note_uid.clone())),
                    (
                        "hid",
                        lbug::Value::String(section.heading_uid.clone().unwrap_or_default()),
                    ),
                    ("sl", lbug::Value::Int64(section.start_line as i64)),
                    ("el", lbug::Value::Int64(section.end_line as i64)),
                    ("th", lbug::Value::String(section.text_hash.clone())),
                    ("tc", lbug::Value::String(section.text_content.clone())),
                    ("wc", lbug::Value::Int64(section.word_count as i64)),
                    (
                        "pr",
                        lbug::Value::Double(section.pagerank_score.unwrap_or(0.0)),
                    ),
                ],
            )?;
            let mut lookup = conn
                .prepare("MATCH (n:Note {uid: $uid}) RETURN n.vault_uid LIMIT 1")
                .map_err(|error| StoreError::Query(format!("prepare section scope: {error}")))?;
            let scope_uid = conn
                .execute(
                    &mut lookup,
                    vec![("uid", lbug::Value::String(section.note_uid.clone()))],
                )
                .map_err(|error| StoreError::Query(format!("read section scope: {error}")))?
                .next()
                .and_then(|row| match row.first() {
                    Some(lbug::Value::String(uid)) => Some(uid.clone()),
                    _ => None,
                });
            if let Some(scope_uid) = scope_uid.filter(|uid| !uid.is_empty()) {
                Self::mark_regex_scope_dirty_on(&conn, &scope_uid, false)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.commit_transaction(&conn),
            Err(error) => {
                let _ = self.rollback_transaction(&conn);
                Err(error)
            }
        }
    }

    pub fn batch_insert_sections(&self, sections: &[Section]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_sections_on(&conn, sections)
    }

    // Shared serialization for strict CREATE and incremental retained-row SET.
    fn sections_fields(s: &Section) -> Vec<(&'static str, lbug::Value)> {
        vec![
            ("uid", lbug::Value::String(s.uid.clone())),
            ("nid", lbug::Value::String(s.note_uid.clone())),
            (
                "hid",
                lbug::Value::String(s.heading_uid.clone().unwrap_or_default()),
            ),
            ("sl", lbug::Value::Int64(s.start_line as i64)),
            ("el", lbug::Value::Int64(s.end_line as i64)),
            ("th", lbug::Value::String(s.text_hash.clone())),
            ("tc", lbug::Value::String(s.text_content.clone())),
            ("wc", lbug::Value::Int64(s.word_count as i64)),
            ("pr", lbug::Value::Double(s.pagerank_score.unwrap_or(0.0))),
        ]
    }

    fn sections_statement(retain: bool) -> String {
        let fields = "uid: $uid, note_uid: $nid, heading_uid: $hid, start_line: $sl, end_line: $el, text_hash: $th, text_content: $tc, word_count: $wc, pagerank_score: $pr";
        if retain {
            let updates = fields
                .split(',')
                .filter_map(|field| {
                    let (property, parameter) =
                        field.trim().split_once(':').expect("static field mapping");
                    (property != "uid").then(|| format!("n.{property} = {}", parameter.trim()))
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("MATCH (n:Section {{uid: $uid}}) SET {updates}")
        } else {
            format!("CREATE (:Section {{{fields}}})")
        }
    }

    pub fn batch_insert_sections_on(
        conn: &crate::db::StoreConnection<'_>,
        sections: &[Section],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(&Self::sections_statement(false))
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for s in sections {
            conn.execute(&mut stmt, Self::sections_fields(s))
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_note_heading_edges(
        &self,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_note_heading_edges_on(&conn, edges)
    }

    /// Insert note-heading edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_note_heading_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (n:Note {uid: $nid}), (h:Heading {uid: $hid}) \
                 CREATE (n)-[:NOTE_HAS_HEADING]->(h)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (note_uid, heading_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("nid", lbug::Value::String(note_uid.to_string())),
                    ("hid", lbug::Value::String(heading_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_note_section_edges(
        &self,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_note_section_edges_on(&conn, edges)
    }

    /// Insert note-section edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_note_section_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (n:Note {uid: $nid}), (s:Section {uid: $sid}) \
                 CREATE (n)-[:NOTE_HAS_SECTION]->(s)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (note_uid, section_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("nid", lbug::Value::String(note_uid.to_string())),
                    ("sid", lbug::Value::String(section_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_heading_section_edges(
        &self,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_heading_section_edges_on(&conn, edges)
    }

    /// Insert heading-section edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_heading_section_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (h:Heading {uid: $hid}), (s:Section {uid: $sid}) \
                 CREATE (h)-[:HEADING_HAS_SECTION]->(s)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (heading_uid, section_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("hid", lbug::Value::String(heading_uid.to_string())),
                    ("sid", lbug::Value::String(section_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_heading_parent_edges(
        &self,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_heading_parent_edges_on(&conn, edges)
    }

    /// Insert heading-parent edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_heading_parent_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (child:Heading {uid: $cid}), (parent:Heading {uid: $pid}) \
                 CREATE (child)-[:HEADING_PARENT]->(parent)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (child_uid, parent_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("cid", lbug::Value::String(child_uid.to_string())),
                    ("pid", lbug::Value::String(parent_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    // ── Brain extension: Tag + Project + cross-reference edges ──────────────

    pub fn insert_tag(&self, tag: &Tag) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "CREATE (:Tag {uid: $uid, vault_uid: $vid, name: $name})",
            vec![
                ("uid", lbug::Value::String(tag.uid.clone())),
                ("vid", lbug::Value::String(tag.vault_uid.clone())),
                ("name", lbug::Value::String(tag.name.clone())),
            ],
        )
    }

    pub fn batch_insert_tags(&self, tags: &[Tag]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_tags_on(&conn, tags)
    }

    /// Insert tags using an externally-provided connection (for transaction batching).
    pub fn batch_insert_tags_on(
        conn: &crate::db::StoreConnection<'_>,
        tags: &[Tag],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare("CREATE (:Tag {uid: $uid, vault_uid: $vid, name: $name})")
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for t in tags {
            conn.execute(
                &mut stmt,
                vec![
                    ("uid", lbug::Value::String(t.uid.clone())),
                    ("vid", lbug::Value::String(t.vault_uid.clone())),
                    ("name", lbug::Value::String(t.name.clone())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn insert_project(&self, project: &Project) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::insert_project_on(&conn, project)
    }

    fn insert_project_on(
        conn: &crate::db::StoreConnection<'_>,
        project: &Project,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "CREATE (:Project {uid: $uid, name: $name, summary: $summary, instance_id: $iid})",
            vec![
                ("uid", lbug::Value::String(project.uid.clone())),
                ("name", lbug::Value::String(project.name.clone())),
                (
                    "summary",
                    lbug::Value::String(project.summary.clone().unwrap_or_default()),
                ),
                ("iid", lbug::Value::String(project.instance_id.clone())),
            ],
        )
    }

    fn merge_project_on(
        conn: &crate::db::StoreConnection<'_>,
        project: &Project,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MERGE (p:Project {uid: $uid}) \
             SET p.name = $name, p.summary = $summary, p.instance_id = $iid",
            vec![
                ("uid", lbug::Value::String(project.uid.clone())),
                ("name", lbug::Value::String(project.name.clone())),
                (
                    "summary",
                    lbug::Value::String(project.summary.clone().unwrap_or_default()),
                ),
                ("iid", lbug::Value::String(project.instance_id.clone())),
            ],
        )
    }

    /// Record a genuinely-unresolved wikilink (`[[Target]]` with no matching
    /// note) so the broken-links query can surface it. `uid` is derived from
    /// the source section + link text by the caller so re-indexing the same
    /// note replaces rather than duplicates. DETACH DELETE-by-uid first makes
    /// the insert idempotent. Table may not exist on older DBs — caller treats
    /// errors as best-effort.
    pub fn insert_unresolved_wikilink(
        &self,
        uid: &str,
        source_note_uid: &str,
        source_path: &str,
        source_title: &str,
        wikilink_text: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (u:UnresolvedWikilink {uid: $uid}) DETACH DELETE u",
            vec![("uid", lbug::Value::String(uid.to_string()))],
        )?;
        exec_params(
            &conn,
            "CREATE (:UnresolvedWikilink {uid: $uid, source_note_uid: $snu, \
             source_path: $sp, source_title: $st, wikilink_text: $wt})",
            vec![
                ("uid", lbug::Value::String(uid.to_string())),
                ("snu", lbug::Value::String(source_note_uid.to_string())),
                ("sp", lbug::Value::String(source_path.to_string())),
                ("st", lbug::Value::String(source_title.to_string())),
                ("wt", lbug::Value::String(wikilink_text.to_string())),
            ],
        )
    }

    /// Batch-insert unresolved wikilinks, reusing ONE connection and prepared
    /// statements. The per-row `insert_unresolved_wikilink` opened a fresh
    /// connection and ran two separate queries per row (~ms each), so a note with
    /// thousands of unresolved links (a big index/MOC note, or a note whose
    /// targets don't exist yet) took ~20ms/link — seconds to a hang. Records are
    /// `(uid, source_note_uid, source_path, source_title, wikilink_text)`.
    pub fn batch_insert_unresolved_wikilinks(
        &self,
        records: &[UnresolvedWikilinkRecord],
    ) -> Result<(), StoreError> {
        if records.is_empty() {
            return Ok(());
        }
        // One explicit transaction for all rows: KuzuDB auto-commits (WAL fsync)
        // per statement otherwise, which is what made the per-row insert take
        // ~ms/link. Prepared statements are reused across the batch.
        let conn = self.begin_transaction()?;
        Self::batch_insert_unresolved_wikilinks_on(&conn, records)?;
        self.commit_transaction(&conn)?;
        Ok(())
    }

    /// Insert unresolved wikilinks on a caller-provided connection, so a larger
    /// transaction (e.g. `reparent_vault`) can batch them with its other work.
    pub fn batch_insert_unresolved_wikilinks_on(
        conn: &crate::db::StoreConnection<'_>,
        records: &[UnresolvedWikilinkRecord],
    ) -> Result<(), StoreError> {
        if records.is_empty() {
            return Ok(());
        }
        let mut del = conn
            .prepare("MATCH (u:UnresolvedWikilink {uid: $uid}) DETACH DELETE u")
            .map_err(|e| StoreError::Query(format!("prepare delete unresolved: {e}")))?;
        let mut cre = conn
            .prepare(
                "CREATE (:UnresolvedWikilink {uid: $uid, source_note_uid: $snu, \
                 source_path: $sp, source_title: $st, wikilink_text: $wt})",
            )
            .map_err(|e| StoreError::Query(format!("prepare create unresolved: {e}")))?;
        for (uid, snu, sp, st, wt) in records {
            conn.execute(&mut del, vec![("uid", lbug::Value::String(uid.clone()))])
                .map_err(|e| StoreError::Query(format!("delete unresolved: {e}")))?;
            conn.execute(
                &mut cre,
                vec![
                    ("uid", lbug::Value::String(uid.clone())),
                    ("snu", lbug::Value::String(snu.clone())),
                    ("sp", lbug::Value::String(sp.clone())),
                    ("st", lbug::Value::String(st.clone())),
                    ("wt", lbug::Value::String(wt.clone())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("create unresolved: {e}")))?;
        }
        Ok(())
    }

    /// Remove all recorded unresolved wikilinks originating from `note_uid`.
    /// Called from `delete_note_cascade` so stale rows do not linger after a
    /// note is re-indexed (e.g. once its target note appears). Best-effort:
    /// silently succeeds if the table does not exist.
    pub fn delete_unresolved_wikilinks_for_note(&self, note_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::delete_unresolved_wikilinks_for_note_on(&conn, note_uid)
    }

    fn delete_unresolved_wikilinks_for_note_on(
        conn: &crate::db::StoreConnection<'_>,
        note_uid: &str,
    ) -> Result<(), StoreError> {
        if let Err(e) = exec_params(
            conn,
            "MATCH (u:UnresolvedWikilink {source_note_uid: $uid}) DETACH DELETE u",
            vec![("uid", lbug::Value::String(note_uid.to_string()))],
        ) {
            tracing::trace!("delete_unresolved_wikilinks_for_note skipped: {e}");
        }
        Ok(())
    }

    /// Insert (or idempotently replace) a Contract node. Mirrors
    /// `insert_project`: DETACH DELETE by UID first so re-indexing a spec
    /// or handler does not accumulate duplicate Contract nodes.
    pub fn insert_contract(&self, contract: &Contract) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (c:Contract {uid: $uid}) DETACH DELETE c",
            vec![("uid", lbug::Value::String(contract.uid.clone()))],
        )?;
        exec_params(
            &conn,
            "CREATE (:Contract {uid: $uid, kind: $kind, verb: $verb, path: $path, \
             operation_id: $op, repo_uid: $repo, source_path: $src, confidence: $conf})",
            vec![
                ("uid", lbug::Value::String(contract.uid.clone())),
                ("kind", lbug::Value::String(contract.kind.clone())),
                (
                    "verb",
                    lbug::Value::String(contract.verb.clone().unwrap_or_default()),
                ),
                (
                    "path",
                    lbug::Value::String(contract.path.clone().unwrap_or_default()),
                ),
                (
                    "op",
                    lbug::Value::String(contract.operation_id.clone().unwrap_or_default()),
                ),
                ("repo", lbug::Value::String(contract.repo_uid.clone())),
                ("src", lbug::Value::String(contract.source_path.clone())),
                ("conf", lbug::Value::Float(contract.confidence)),
            ],
        )
    }

    /// Delete all Contract nodes for a given repo in one query, so re-indexing
    /// starts clean without per-contract DELETE round-trips.
    pub fn clear_repo_contracts(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::clear_repo_contracts_on(&conn, repo_uid)
    }

    /// Like [`clear_repo_contracts`](Self::clear_repo_contracts) but operates on
    /// an existing connection/transaction.
    pub fn clear_repo_contracts_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (c:Contract) WHERE c.repo_uid = $repo DETACH DELETE c",
            vec![("repo", lbug::Value::String(repo_uid.to_string()))],
        )
    }

    /// Bulk-insert Contract nodes via COPY FROM CSV (one connection, one query).
    pub fn batch_insert_contracts(&self, contracts: &[Contract]) -> Result<(), StoreError> {
        if contracts.is_empty() {
            return Ok(());
        }
        let conn = self.conn()?;
        Self::batch_insert_contracts_on(&conn, contracts)
    }

    /// Like [`batch_insert_contracts`](Self::batch_insert_contracts) but
    /// operates on an existing connection/transaction. The tempdir holding the
    /// staged CSV is kept alive for the whole call so it outlives the COPY.
    pub fn batch_insert_contracts_on(
        conn: &crate::db::StoreConnection<'_>,
        contracts: &[Contract],
    ) -> Result<(), StoreError> {
        if contracts.is_empty() {
            return Ok(());
        }
        let tmp_dir =
            tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
        let csv_path = tmp_dir.path().join("contracts.csv");
        write_contracts_csv(contracts, &csv_path)?;
        let csv_str = csv_path.display().to_string().replace('\\', "/");
        conn.query(&format!("COPY Contract FROM '{csv_str}' {COPY_CSV_OPTS}"))
            .map_err(|e| StoreError::Query(format!("COPY Contract: {e}")))?;
        Ok(())
    }

    pub fn batch_insert_wikilink_to_note_edges(
        &self,
        edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_wikilink_to_note_edges_on(&conn, edges)
    }

    /// Insert wikilink-to-note edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_wikilink_to_note_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (s:Section {uid: $sid}), (n:Note {uid: $nid}) \
                 CREATE (s)-[:WIKILINK_TO_NOTE {confidence: $conf, display: $disp, target: $tgt}]->(n)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (sec_uid, note_uid, conf, display, target) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("sid", lbug::Value::String(sec_uid.to_string())),
                    ("nid", lbug::Value::String(note_uid.to_string())),
                    ("conf", lbug::Value::Double(*conf as f64)),
                    ("disp", lbug::Value::String(display.to_string())),
                    ("tgt", lbug::Value::String(target.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_wikilink_to_heading_edges(
        &self,
        edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_wikilink_to_heading_edges_on(&conn, edges)
    }

    /// Insert wikilink-to-heading edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_wikilink_to_heading_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str, f32, &str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (s:Section {uid: $sid}), (h:Heading {uid: $hid}) \
                 CREATE (s)-[:WIKILINK_TO_HEADING {confidence: $conf, display: $disp, target: $tgt}]->(h)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (sec_uid, head_uid, conf, display, target) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("sid", lbug::Value::String(sec_uid.to_string())),
                    ("hid", lbug::Value::String(head_uid.to_string())),
                    ("conf", lbug::Value::Double(*conf as f64)),
                    ("disp", lbug::Value::String(display.to_string())),
                    ("tgt", lbug::Value::String(target.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_note_tag_edges(&self, edges: &[(&str, &str)]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_note_tag_edges_on(&conn, edges)
    }

    /// Insert note-tag edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_note_tag_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (n:Note {uid: $nid}), (t:Tag {uid: $tid}) \
                 CREATE (n)-[:NOTE_TAGGED_WITH]->(t)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (note_uid, tag_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("nid", lbug::Value::String(note_uid.to_string())),
                    ("tid", lbug::Value::String(tag_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    pub fn batch_insert_section_tag_edges(&self, edges: &[(&str, &str)]) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_section_tag_edges_on(&conn, edges)
    }

    /// Insert section-tag edges using an externally-provided connection (for transaction batching).
    pub fn batch_insert_section_tag_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (s:Section {uid: $sid}), (t:Tag {uid: $tid}) \
                 CREATE (s)-[:SECTION_TAGGED_WITH]->(t)",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        for (section_uid, tag_uid) in edges {
            conn.execute(
                &mut stmt,
                vec![
                    ("sid", lbug::Value::String(section_uid.to_string())),
                    ("tid", lbug::Value::String(tag_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        }
        Ok(())
    }

    // ── Upsert helpers (delete-then-create) ──────────────────────────────
    //
    // LadybugDB/Kuzu doesn't support MERGE or SET for most node types.
    // The established pattern (see `update_repo_sha`) is: read → DETACH
    // DELETE → re-CREATE. These helpers formalize this for node types
    // that need idempotent re-insertion (e.g. project materialization).

    /// Upsert a Note node. Deletes the existing Note (cascading headings,
    /// sections, and all incident edges) then re-inserts it.
    pub fn upsert_note(&self, note: &Note) -> Result<(), StoreError> {
        // delete_note_cascade is a no-op when the UID does not exist.
        self.delete_note_cascade(&note.uid)?;
        self.insert_note(note)
    }

    /// Upsert a Project node. DETACH DELETEs any existing node with the
    /// same UID **and** any existing node with the same name
    /// (case-insensitive), then re-creates it. The name-based cleanup
    /// prevents duplicate Project nodes when `instance_id` changes
    /// between materializer runs (which changes the UID).
    pub fn upsert_project(&self, project: &Project) -> Result<(), StoreError> {
        let conn = self.conn()?;

        // Delete by exact UID (fast path — covers the common case).
        exec_params(
            &conn,
            "MATCH (p:Project {uid: $uid}) DETACH DELETE p",
            vec![("uid", lbug::Value::String(project.uid.clone()))],
        )?;

        // Also delete any project with the same name regardless of UID.
        // LadybugDB has no toLower(), so we list all projects and delete
        // matches by UID in a second pass.
        let all = self.list_projects()?;
        let needle = project.name.to_lowercase();
        for existing in &all {
            if existing.uid != project.uid && existing.name.to_lowercase() == needle {
                exec_params(
                    &conn,
                    "MATCH (p:Project {uid: $uid}) DETACH DELETE p",
                    vec![("uid", lbug::Value::String(existing.uid.clone()))],
                )?;
            }
        }

        self.insert_project(project)
    }

    /// Upsert a batch of sections. For each section, deletes it by UID
    /// (DETACH DELETE to remove incident edges) then re-inserts.
    pub fn batch_upsert_sections(&self, sections: &[Section]) -> Result<(), StoreError> {
        let conn = self.conn()?;

        // Delete existing sections.
        let mut del_stmt = conn
            .prepare("MATCH (s:Section {uid: $uid}) DETACH DELETE s")
            .map_err(|e| StoreError::Query(format!("prepare delete: {e}")))?;
        for s in sections {
            conn.execute(
                &mut del_stmt,
                vec![("uid", lbug::Value::String(s.uid.clone()))],
            )
            .map_err(|e| StoreError::Query(format!("execute delete: {e}")))?;
        }

        // Re-insert.
        let mut ins_stmt = conn
            .prepare(
                "CREATE (:Section {uid: $uid, note_uid: $nid, heading_uid: $hid, \
                 start_line: $sl, end_line: $el, text_hash: $th, text_content: $tc, \
                 word_count: $wc, pagerank_score: $pr})",
            )
            .map_err(|e| StoreError::Query(format!("prepare insert: {e}")))?;
        for s in sections {
            conn.execute(
                &mut ins_stmt,
                vec![
                    ("uid", lbug::Value::String(s.uid.clone())),
                    ("nid", lbug::Value::String(s.note_uid.clone())),
                    (
                        "hid",
                        lbug::Value::String(s.heading_uid.clone().unwrap_or_default()),
                    ),
                    ("sl", lbug::Value::Int64(s.start_line as i64)),
                    ("el", lbug::Value::Int64(s.end_line as i64)),
                    ("th", lbug::Value::String(s.text_hash.clone())),
                    ("tc", lbug::Value::String(s.text_content.clone())),
                    ("wc", lbug::Value::Int64(s.word_count as i64)),
                    ("pr", lbug::Value::Double(s.pagerank_score.unwrap_or(0.0))),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute insert: {e}")))?;
        }
        Ok(())
    }

    /// Delete a Note and everything that belongs to it: all Headings, all
    /// Sections, and every edge involving any of those nodes (both
    /// containment and cross-reference).
    ///
    /// LadybugDB's Cypher dialect supports `DETACH DELETE` which removes
    /// the node along with all its attached relationships in one shot —
    /// that's what makes this cascade tractable without enumerating every
    /// individual REL TABLE the new nodes participate in.
    ///
    /// This is the foundation of incremental updates: on every file
    /// modify, the watcher calls `delete_note_cascade(note_uid)` then
    /// re-inserts the freshly-parsed Note + descendants. UIDs are stable
    /// across edits (content_hash is in `Note.content_hash`, not in
    /// `Note.uid`), so any inbound wikilinks from other notes survive the
    /// cycle naturally — they get reattached to the same target_uid on
    /// the next reindex pass.
    pub fn delete_note_cascade(&self, note_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::delete_note_cascade_on(&conn, note_uid)
    }

    /// Atomically delete one note and all of its owned graph data.
    pub fn delete_note_cascade_atomic(&self, note_uid: &str) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        if let Err(error) = Self::delete_note_cascade_on(&conn, note_uid) {
            return match self.rollback_transaction(&conn) {
                Ok(()) => Err(error),
                Err(rollback) => Err(StoreError::Query(format!(
                    "{error}; atomic note deletion rollback failed: {rollback}"
                ))),
            };
        }
        self.commit_transaction(&conn)
    }

    fn delete_note_cascade_on(
        conn: &crate::db::StoreConnection<'_>,
        note_uid: &str,
    ) -> Result<(), StoreError> {
        // 1. Drop every Section whose ownership property references this
        //    note, including fragments whose NOTE_HAS_SECTION edge is missing.
        //    DETACH removes the
        //    NOTE_HAS_SECTION, HEADING_HAS_SECTION, WIKILINK_TO_NOTE
        //    (incoming) and SECTION_TAGGED_WITH edges along with it.
        exec_params(
            conn,
            "MATCH (s:Section) WHERE s.note_uid = $uid DETACH DELETE s",
            vec![("uid", lbug::Value::String(note_uid.to_string()))],
        )?;

        // 2. Drop Sections whose ownership edge references this note. This
        //    independent pass also handles a missing or corrupt note_uid
        //    property.
        exec_params(
            conn,
            "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_SECTION]->(s:Section) DETACH DELETE s",
            vec![("uid", lbug::Value::String(note_uid.to_string()))],
        )?;

        // 3. Drop every Heading whose ownership property references this
        //    note, including fragments whose NOTE_HAS_HEADING edge is missing.
        //    DETACH removes
        //    NOTE_HAS_HEADING, HEADING_HAS_SECTION (already gone if its
        //    section was dropped above), HEADING_PARENT (both directions),
        //    and WIKILINK_TO_HEADING (incoming).
        exec_params(
            conn,
            "MATCH (h:Heading) WHERE h.note_uid = $uid DETACH DELETE h",
            vec![("uid", lbug::Value::String(note_uid.to_string()))],
        )?;

        // 4. Drop Headings whose ownership edge references this note. This
        //    independent pass also handles a missing or corrupt note_uid
        //    property.
        exec_params(
            conn,
            "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_HEADING]->(h:Heading) DETACH DELETE h",
            vec![("uid", lbug::Value::String(note_uid.to_string()))],
        )?;

        // 5. Drop the Note itself. DETACH removes VAULT_HAS_NOTE,
        //    NOTE_TAGGED_WITH, PROJECT_INCLUDES_NOTE, and any incoming
        //    WIKILINK_TO_NOTE edges from other notes' sections.
        exec_params(
            conn,
            "MATCH (n:Note {uid: $uid}) DETACH DELETE n",
            vec![("uid", lbug::Value::String(note_uid.to_string()))],
        )?;

        // 6. Drop any recorded unresolved-wikilink rows for this note so they
        //    do not linger after re-index (e.g. once the target note appears).
        Self::delete_unresolved_wikilinks_for_note_on(conn, note_uid)?;

        Ok(())
    }

    /// Retention must preserve strict CREATE's refusal to steal another owner's UID.
    fn retained_owner_on(
        conn: &crate::db::StoreConnection<'_>,
        label: &str,
        property: &str,
        uid: &str,
        expected: &str,
    ) -> Result<bool, StoreError> {
        let mut statement = conn
            .prepare(&format!(
                "MATCH (n:{label} {{uid: $uid}}) RETURN n.{property}"
            ))
            .map_err(|e| StoreError::Query(format!("prepare retained ownership: {e}")))?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![("uid", lbug::Value::String(uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("read retained ownership: {e}")))?;
        match rows.next() {
            None => Ok(false),
            Some(row) if matches!(row.first(), Some(lbug::Value::String(owner)) if owner == expected) => {
                Ok(true)
            }
            Some(_) => Err(StoreError::Query(format!(
                "refusing to retain {label} {uid} owned by another {property}"
            ))),
        }
    }

    /// Apply a complete incremental vault refresh in one transaction.
    ///
    /// Every incumbent replacement/removal, every replacement node and edge,
    /// the vault's rebuilt wikilinks, and orphan-tag cleanup commit together.
    /// Any pre-commit failure rolls the entire old graph back.
    #[allow(clippy::too_many_arguments)]
    pub fn incremental_vault_refresh_atomically(
        &self,
        vault: &Vault,
        delete_note_uids: &[String],
        rebuild_link_source_uids: &[String],
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
        unresolved_wikilinks: &[UnresolvedWikilinkRecord],
        typed_edges: &[ResolvedEdge],
        project_note_edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        self.incremental_vault_refresh_with_tag_cleanup(
            vault,
            delete_note_uids,
            rebuild_link_source_uids,
            notes,
            headings,
            sections,
            vault_note_edges,
            note_heading_edges,
            note_section_edges,
            heading_section_edges,
            heading_parent_edges,
            tags,
            note_tag_edges,
            section_tag_edges,
            wikilink_to_note_edges,
            wikilink_to_heading_edges,
            unresolved_wikilinks,
            typed_edges,
            project_note_edges,
            true,
        )
    }

    /// Transactional refresh with optional deferred orphan-tag cleanup for a
    /// watcher batch whose later prepared notes may reuse incumbent tags.
    #[allow(clippy::too_many_arguments)]
    pub fn incremental_vault_refresh_with_tag_cleanup(
        &self,
        vault: &Vault,
        delete_note_uids: &[String],
        rebuild_link_source_uids: &[String],
        notes: &[Note],
        headings: &[Heading],
        sections: &[Section],
        vault_note_edges: &[(&str, &str)],
        note_heading_edges: &[(&str, &str)],
        note_section_edges: &[(&str, &str)],
        heading_section_edges: &[(&str, &str)],
        heading_parent_edges: &[(&str, &str)],
        tags: &[Tag],
        note_tag_edges: &[(&str, &str)],
        section_tag_edges: &[(&str, &str)],
        wikilink_to_note_edges: &[(&str, &str, f32, &str, &str)],
        wikilink_to_heading_edges: &[(&str, &str, f32, &str, &str)],
        unresolved_wikilinks: &[UnresolvedWikilinkRecord],
        typed_edges: &[ResolvedEdge],
        project_note_edges: &[(&str, &str)],
        prune_tags: bool,
    ) -> Result<(), StoreError> {
        refuse_control_chars_in_source_name("vault", &vault.name)?;
        let conn = self.begin_transaction()?;
        let mutation = (|| {
            exec_params(
                &conn,
                "MERGE (v:Vault {uid: $uid}) SET v.name = $name, v.root_path = $rp, v.instance_id = $iid",
                vec![
                    ("uid", lbug::Value::String(vault.uid.clone())),
                    ("name", lbug::Value::String(vault.name.clone())),
                    ("rp", lbug::Value::String(vault.root_path.clone())),
                    ("iid", lbug::Value::String(vault.instance_id.clone())),
                ],
            )?;
            // Rebuild every successfully-parsed source's outgoing links. This
            // preserves inbound links to replaced targets and makes title
            // resolution a function of the prospective graph, not file order.
            for note_uid in rebuild_link_source_uids {
                exec_params(
                    &conn,
                    "MATCH (s:Section) WHERE s.note_uid = $uid \
                     MATCH (s)-[r:WIKILINK_TO_NOTE]->() DELETE r",
                    vec![("uid", lbug::Value::String(note_uid.clone()))],
                )?;
                exec_params(
                    &conn,
                    "MATCH (s:Section) WHERE s.note_uid = $uid \
                     MATCH (s)-[r:WIKILINK_TO_HEADING]->() DELETE r",
                    vec![("uid", lbug::Value::String(note_uid.clone()))],
                )?;
                Self::delete_unresolved_wikilinks_for_note_on(&conn, note_uid)?;
                for rel in ["SUPERSEDES", "DEPENDS_ON", "CAUSED_BY", "RELATES_TO"] {
                    exec_params(
                        &conn,
                        &format!("MATCH (n:Note {{uid: $uid}})-[r:{rel}]->() DELETE r"),
                        vec![("uid", lbug::Value::String(note_uid.clone()))],
                    )?;
                }
            }
            let _incoming_notes = unique_uid_set("Note", notes.iter().map(|n| n.uid.as_str()))?;
            let _incoming_sections =
                unique_uid_set("Section", sections.iter().map(|s| s.uid.as_str()))?;
            let mut retained_notes = std::collections::HashSet::new();
            let mut retained_sections = std::collections::HashSet::new();
            for note in notes {
                if !delete_note_uids.contains(&note.uid) {
                    continue; // Fresh inputs retain strict CREATE collision behavior.
                }
                if Self::retained_owner_on(&conn, "Note", "vault_uid", &note.uid, &note.vault_uid)?
                {
                    retained_notes.insert(note.uid.as_str());
                    exec_params(
                        &conn,
                        &Self::notes_statement(true),
                        Self::notes_fields(note),
                    )?;
                    // Recreate ordinary membership; retain the Note and its code references.
                    for relation in ["VAULT_HAS_NOTE", "PROJECT_INCLUDES_NOTE"] {
                        exec_params(
                            &conn,
                            &format!("MATCH ()-[r:{relation}]->(n:Note {{uid: $uid}}) DELETE r"),
                            vec![("uid", lbug::Value::String(note.uid.clone()))],
                        )?;
                    }
                    exec_params(
                        &conn,
                        "MATCH (n:Note {uid: $uid})-[r:NOTE_TAGGED_WITH]->() DELETE r",
                        vec![("uid", lbug::Value::String(note.uid.clone()))],
                    )?;
                }
            }
            for section in sections {
                if retained_notes.contains(section.note_uid.as_str())
                    && Self::retained_owner_on(
                        &conn,
                        "Section",
                        "note_uid",
                        &section.uid,
                        &section.note_uid,
                    )?
                {
                    retained_sections.insert(section.uid.as_str());
                    exec_params(
                        &conn,
                        &Self::sections_statement(true),
                        Self::sections_fields(section),
                    )?;
                    for relation in [
                        "SECTION_TAGGED_WITH",
                        "WIKILINK_TO_NOTE",
                        "WIKILINK_TO_HEADING",
                    ] {
                        exec_params(
                            &conn,
                            &format!("MATCH (s:Section {{uid: $uid}})-[r:{relation}]->() DELETE r"),
                            vec![("uid", lbug::Value::String(section.uid.clone()))],
                        )?;
                    }
                }
            }
            for note_uid in delete_note_uids {
                if !retained_notes.contains(note_uid.as_str()) {
                    Self::delete_note_cascade_on(&conn, note_uid)?;
                    continue;
                }
                // Property and edge passes include orphaned/corrupt ownership fragments.
                for query in [
                    "MATCH (s:Section) WHERE s.note_uid = $uid AND NOT s.uid IN $keep DETACH DELETE s",
                    "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_SECTION]->(s:Section) WHERE NOT s.uid IN $keep DETACH DELETE s",
                ] {
                    exec_params(
                        &conn,
                        query,
                        vec![
                            ("uid", lbug::Value::String(note_uid.clone())),
                            (
                                "keep",
                                lbug::Value::List(
                                    lbug::LogicalType::String,
                                    retained_sections
                                        .iter()
                                        .map(|uid| lbug::Value::String((*uid).to_string()))
                                        .collect(),
                                ),
                            ),
                        ],
                    )?;
                }
                for query in [
                    "MATCH (h:Heading) WHERE h.note_uid = $uid DETACH DELETE h",
                    "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_HEADING]->(h:Heading) DETACH DELETE h",
                    "MATCH (n:Note {uid: $uid})-[r:NOTE_HAS_SECTION]->() DELETE r",
                ] {
                    exec_params(
                        &conn,
                        query,
                        vec![("uid", lbug::Value::String(note_uid.clone()))],
                    )?;
                }
            }
            let fresh_notes: Vec<_> = notes
                .iter()
                .filter(|n| !retained_notes.contains(n.uid.as_str()))
                .cloned()
                .collect();
            let fresh_sections: Vec<_> = sections
                .iter()
                .filter(|s| !retained_sections.contains(s.uid.as_str()))
                .cloned()
                .collect();
            Self::bulk_vault_write_on(
                &conn,
                &fresh_notes,
                headings,
                &fresh_sections,
                vault_note_edges,
                note_heading_edges,
                note_section_edges,
                heading_section_edges,
                heading_parent_edges,
                tags,
                note_tag_edges,
                section_tag_edges,
                wikilink_to_note_edges,
                wikilink_to_heading_edges,
            )?;
            Self::batch_insert_unresolved_wikilinks_on(&conn, unresolved_wikilinks)?;
            Self::batch_insert_edges_on(&conn, typed_edges)?;
            Self::restore_incremental_project_note_edges_on(&conn, project_note_edges)?;
            if prune_tags {
                exec_params(
                    &conn,
                    "MATCH (t:Tag) WHERE t.vault_uid = $vid \
                 AND NOT (t)<-[:NOTE_TAGGED_WITH]-() \
                 AND NOT (t)<-[:SECTION_TAGGED_WITH]-() DETACH DELETE t",
                    vec![("vid", lbug::Value::String(vault.uid.clone()))],
                )?;
            }
            Self::mark_regex_scope_dirty_on(&conn, &vault.uid, false)?;
            Ok(())
        })();
        if let Err(error) = mutation {
            return match self.rollback_transaction(&conn) {
                Ok(()) => Err(error),
                Err(rollback) => Err(StoreError::Query(format!(
                    "{error}; incremental vault refresh rollback failed: {rollback}"
                ))),
            };
        }
        self.commit_transaction(&conn)
    }

    /// Cascade-delete a Vault and every Note belonging to it using bulk
    /// DETACH DELETE queries scoped by `vault_uid` — avoids the O(N) per-note
    /// query loop that was issuing 4 queries × N notes.
    ///
    /// Order of operations (within a single transaction):
    ///   1. Count notes (before deleting, so we can return the count).
    ///   2. Delete Sections by note_uid property and NOTE_HAS_SECTION edge.
    ///   3. Delete Headings by note_uid property and NOTE_HAS_HEADING edge.
    ///   4. Delete UnresolvedWikilinks via cross-node join on source_note_uid.
    ///   5. Delete all Note nodes (vault_uid property; DETACH removes
    ///      VAULT_HAS_NOTE, NOTE_TAGGED_WITH, PROJECT_INCLUDES_NOTE, and
    ///      all incoming WIKILINK_TO_NOTE / WIKILINK_TO_HEADING edges).
    ///   6. Delete Tag nodes belonging to this vault.
    ///   7. Delete the Vault node itself.
    ///
    /// `delete_note_cascade` is kept as-is for incremental single-note deletions.
    pub fn delete_vault_cascade(&self, vault_uid: &str) -> Result<usize, StoreError> {
        Ok(self
            .delete_vault_cascade_with_outcome(vault_uid)?
            .notes_deleted)
    }

    /// Cascade-delete a vault and report whether any row targeted by the
    /// cascade existed. This distinguishes a confirmed no-op from deletion of
    /// an empty Vault or orphan Tag rows, both of which still mutate the graph.
    pub fn delete_vault_cascade_with_outcome(
        &self,
        vault_uid: &str,
    ) -> Result<DeleteVaultCascadeOutcome, StoreError> {
        Self::legacy_mutation_result(self.delete_vault_cascade_with_classified_outcome(vault_uid))
    }

    /// Cascade-delete a vault while retaining commit ambiguity as data.
    ///
    /// The preflight and every post-error liveness check use exact Vault,
    /// Note, and Tag UIDs. The probe opens a connection distinct from the
    /// transaction connection, so a failed transaction handle is never reused
    /// as liveness evidence.
    pub fn delete_vault_cascade_with_classified_outcome(
        &self,
        vault_uid: &str,
    ) -> Result<MutationOutcome<DeleteVaultCascadeOutcome>, StoreError> {
        self.delete_vault_cascade_with_classified_outcome_inner(
            vault_uid,
            VaultCascadeFaults::default(),
        )
    }

    #[cfg(test)]
    fn delete_vault_cascade_with_classified_outcome_and_faults(
        &self,
        vault_uid: &str,
        faults: VaultCascadeFaults,
    ) -> Result<MutationOutcome<DeleteVaultCascadeOutcome>, StoreError> {
        self.delete_vault_cascade_with_classified_outcome_inner(vault_uid, faults)
    }

    fn delete_vault_cascade_with_classified_outcome_inner(
        &self,
        vault_uid: &str,
        faults: VaultCascadeFaults,
    ) -> Result<MutationOutcome<DeleteVaultCascadeOutcome>, StoreError> {
        let before = self.vault_deletion_snapshot(vault_uid)?;
        let value = DeleteVaultCascadeOutcome {
            notes_deleted: before.note_uids.len(),
            changed: !before.is_empty(),
        };
        if before.is_empty() {
            return Ok(MutationOutcome {
                disposition: MutationDisposition::ConfirmedNoChange,
                confirmed_changed: false,
                value,
                primary_failure: None,
                mutation_warnings: Vec::new(),
            });
        }

        let conn = self.begin_transaction()?;
        let mutation =
            Self::delete_vault_cascade_with_outcome_on_with_faults(&conn, vault_uid, faults);
        if let Err(primary) = mutation {
            return match self.rollback_transaction(&conn) {
                Ok(()) => Err(primary),
                Err(rollback) => self.classify_failed_vault_attempt(
                    vault_uid,
                    &before,
                    value,
                    primary,
                    Some(rollback),
                    faults,
                    false,
                ),
            };
        }
        if let Err(primary) = Self::mark_regex_scope_dirty_on(&conn, vault_uid, true) {
            return match self.rollback_transaction(&conn) {
                Ok(()) => Err(primary),
                Err(rollback) => self.classify_failed_vault_attempt(
                    vault_uid,
                    &before,
                    value,
                    primary,
                    Some(rollback),
                    faults,
                    false,
                ),
            };
        }

        let commit = if faults.commit_before {
            Err(StoreError::Query(
                "injected commit failure before commit acknowledgement".to_string(),
            ))
        } else {
            self.commit_transaction(&conn).and_then(|()| {
                if faults.commit_after {
                    Err(StoreError::Query(
                        "injected commit failure after durable commit".to_string(),
                    ))
                } else {
                    Ok(())
                }
            })
        };
        match commit {
            Ok(()) => Ok(MutationOutcome {
                disposition: MutationDisposition::CommittedComplete,
                confirmed_changed: true,
                value,
                primary_failure: None,
                mutation_warnings: Vec::new(),
            }),
            Err(primary) => {
                let rollback = self.rollback_transaction(&conn).err();
                self.classify_failed_vault_attempt(
                    vault_uid, &before, value, primary, rollback, faults, true,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_failed_vault_attempt(
        &self,
        vault_uid: &str,
        before: &VaultDeletionSnapshot,
        value: DeleteVaultCascadeOutcome,
        primary: StoreError,
        rollback: Option<StoreError>,
        faults: VaultCascadeFaults,
        commit_stage: bool,
    ) -> Result<MutationOutcome<DeleteVaultCascadeOutcome>, StoreError> {
        let failure_stage = if commit_stage {
            "vault-commit"
        } else {
            "vault-delete"
        };
        let probe = if faults.probe {
            Err(StoreError::Query(
                "injected vault liveness probe failure".to_string(),
            ))
        } else {
            self.vault_deletion_snapshot(vault_uid)
        };
        match probe {
            Ok(after) => match Self::exact_snapshot_state(before, &after) {
                ExactSnapshotState::WhollyLive => {
                    let rollback_context = rollback
                        .map(|error| format!("; rollback failed: {error}"))
                        .unwrap_or_default();
                    Err(StoreError::Query(format!(
                        "{primary}{rollback_context}; exact vault snapshot remained live"
                    )))
                }
                ExactSnapshotState::WhollyAbsent => Ok(MutationOutcome {
                    disposition: MutationDisposition::CommittedComplete,
                    confirmed_changed: true,
                    value,
                    primary_failure: None,
                    mutation_warnings: vec![MutationFailure::new(failure_stage, primary)],
                }),
                ExactSnapshotState::Mixed => Ok(MutationOutcome {
                    disposition: MutationDisposition::Ambiguous,
                    confirmed_changed: false,
                    value,
                    primary_failure: Some(MutationFailure::new(
                        failure_stage,
                        format!(
                            "{primary}; exact atomic vault snapshot was mixed{}",
                            rollback
                                .map(|error| format!("; rollback failed: {error}"))
                                .unwrap_or_default()
                        ),
                    )),
                    mutation_warnings: Vec::new(),
                }),
            },
            Err(probe) => Ok(MutationOutcome {
                disposition: MutationDisposition::Ambiguous,
                confirmed_changed: false,
                value,
                primary_failure: Some(MutationFailure::new(
                    failure_stage,
                    format!(
                        "{primary}; vault liveness probe failed: {probe}{}",
                        rollback
                            .map(|error| format!("; rollback failed: {error}"))
                            .unwrap_or_default()
                    ),
                )),
                mutation_warnings: Vec::new(),
            }),
        }
    }

    fn vault_deletion_snapshot(
        &self,
        vault_uid: &str,
    ) -> Result<VaultDeletionSnapshot, StoreError> {
        let conn = self.conn()?;
        Ok(VaultDeletionSnapshot {
            vault_uids: Self::exact_uids_on(
                &conn,
                "MATCH (v:Vault) WHERE v.uid = $scope RETURN v.uid",
                "scope",
                vault_uid,
                "Vault",
            )?,
            note_uids: Self::exact_uids_on(
                &conn,
                "MATCH (n:Note) WHERE n.vault_uid = $scope RETURN n.uid",
                "scope",
                vault_uid,
                "Note",
            )?,
            tag_uids: Self::exact_uids_on(
                &conn,
                "MATCH (t:Tag) WHERE t.vault_uid = $scope RETURN t.uid",
                "scope",
                vault_uid,
                "Tag",
            )?,
        })
    }

    fn exact_uids_on(
        conn: &crate::db::StoreConnection<'_>,
        query: &str,
        parameter: &'static str,
        scope: &str,
        label: &str,
    ) -> Result<std::collections::BTreeSet<String>, StoreError> {
        let mut statement = conn.prepare(query).map_err(|error| {
            StoreError::Query(format!("prepare exact {label} snapshot: {error}"))
        })?;
        let rows = conn
            .execute(
                &mut statement,
                vec![(parameter, lbug::Value::String(scope.to_string()))],
            )
            .map_err(|error| {
                StoreError::Query(format!("execute exact {label} snapshot: {error}"))
            })?;
        let mut uids = std::collections::BTreeSet::new();
        for row in rows {
            let Some(lbug::Value::String(uid)) = row.first() else {
                return Err(StoreError::Query(format!(
                    "malformed exact {label} snapshot identity: {:?}",
                    row.first()
                )));
            };
            if !uids.insert(uid.clone()) {
                return Err(StoreError::Query(format!(
                    "duplicate exact {label} snapshot identity: {uid}"
                )));
            }
        }
        Ok(uids)
    }

    fn exact_snapshot_state(
        before: &VaultDeletionSnapshot,
        after: &VaultDeletionSnapshot,
    ) -> ExactSnapshotState {
        if before == after {
            ExactSnapshotState::WhollyLive
        } else if after.is_empty() {
            ExactSnapshotState::WhollyAbsent
        } else {
            ExactSnapshotState::Mixed
        }
    }

    fn legacy_mutation_result<T>(
        outcome: Result<MutationOutcome<T>, StoreError>,
    ) -> Result<T, StoreError> {
        let outcome = outcome?;
        match outcome.disposition {
            MutationDisposition::ConfirmedNoChange | MutationDisposition::CommittedComplete => {
                Ok(outcome.value)
            }
            MutationDisposition::CommittedPartial | MutationDisposition::Ambiguous => {
                let failure = outcome.primary_failure.ok_or_else(|| {
                    StoreError::Query(format!(
                        "{:?} mutation outcome omitted its primary failure",
                        outcome.disposition
                    ))
                })?;
                Err(StoreError::Query(format!(
                    "{}: {}",
                    failure.stage, failure.message
                )))
            }
        }
    }

    /// Cascade-delete a vault's data using an externally-provided transaction
    /// connection, without opening or committing a transaction of its own.
    ///
    /// This lets the caller fold the delete into the SAME transaction as the
    /// re-insert (see [`Self::bulk_vault_reindex_write`]) so concurrent readers
    /// never observe the empty intermediate between the delete and the insert.
    /// Returns the number of notes that were present before the delete.
    pub fn delete_vault_cascade_on(
        conn: &crate::db::StoreConnection<'_>,
        vault_uid: &str,
    ) -> Result<usize, StoreError> {
        Ok(Self::delete_vault_cascade_with_outcome_on(conn, vault_uid)?.notes_deleted)
    }

    fn delete_vault_cascade_with_outcome_on(
        conn: &crate::db::StoreConnection<'_>,
        vault_uid: &str,
    ) -> Result<DeleteVaultCascadeOutcome, StoreError> {
        Self::delete_vault_cascade_with_outcome_on_with_faults(
            conn,
            vault_uid,
            VaultCascadeFaults::default(),
        )
    }

    fn delete_vault_cascade_with_outcome_on_with_faults(
        conn: &crate::db::StoreConnection<'_>,
        vault_uid: &str,
        faults: VaultCascadeFaults,
    ) -> Result<DeleteVaultCascadeOutcome, StoreError> {
        let count_matches = |query: &str, context: &str| -> Result<usize, StoreError> {
            let mut stmt = conn
                .prepare(query)
                .map_err(|e| StoreError::Query(format!("prepare {context}: {e}")))?;
            let rows = conn
                .execute(
                    &mut stmt,
                    vec![("vid", lbug::Value::String(vault_uid.to_string()))],
                )
                .map_err(|e| StoreError::Query(format!("execute {context}: {e}")))?;
            Ok(rows
                .filter_map(|row| {
                    row.first().and_then(|v| match v {
                        lbug::Value::Int64(n) => Some(*n as usize),
                        _ => None,
                    })
                })
                .next()
                .unwrap_or(0))
        };
        let count = count_matches(
            "MATCH (n:Note) WHERE n.vault_uid = $vid RETURN count(n)",
            "note count",
        )?;
        let vault_count = count_matches(
            "MATCH (v:Vault) WHERE v.uid = $vid RETURN count(v)",
            "vault count",
        )?;
        let tag_count = count_matches(
            "MATCH (t:Tag) WHERE t.vault_uid = $vid RETURN count(t)",
            "tag count",
        )?;
        let changed = count > 0 || vault_count > 0 || tag_count > 0;

        if faults.before_delete {
            return Err(StoreError::Query(
                "injected vault failure before delete".to_string(),
            ));
        }

        // 1. Delete all Sections whose ownership property references notes in
        //    this vault, including fragments whose NOTE_HAS_SECTION edge is
        //    missing.
        exec_params(
            conn,
            "MATCH (n:Note), (s:Section) \
             WHERE n.vault_uid = $vid AND s.note_uid = n.uid \
             DETACH DELETE s",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        // 2. Delete Sections whose ownership edge references notes in this
        //    vault. This independent pass also handles a missing or corrupt
        //    note_uid property.
        exec_params(
            conn,
            "MATCH (n:Note {vault_uid: $vid})-[:NOTE_HAS_SECTION]->(s:Section) DETACH DELETE s",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        // 3. Delete all Headings whose ownership property references notes in
        //    this vault, including fragments whose NOTE_HAS_HEADING edge is
        //    missing.
        exec_params(
            conn,
            "MATCH (n:Note), (h:Heading) \
             WHERE n.vault_uid = $vid AND h.note_uid = n.uid \
             DETACH DELETE h",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        // 4. Delete Headings whose ownership edge references notes in this
        //    vault. This independent pass also handles a missing or corrupt
        //    note_uid property.
        exec_params(
            conn,
            "MATCH (n:Note {vault_uid: $vid})-[:NOTE_HAS_HEADING]->(h:Heading) DETACH DELETE h",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        // 5. Delete UnresolvedWikilinks whose source note belongs to this vault.
        //    Uses a cross-node join: LadybugDB supports `MATCH (a), (b) WHERE a.prop = b.prop`.
        //    Best-effort: silently skip if the table does not exist on older DBs.
        {
            let uwl_result = (|| -> Result<(), StoreError> {
                let mut stmt = conn
                    .prepare(
                        "MATCH (n:Note), (u:UnresolvedWikilink) \
                         WHERE n.vault_uid = $vid AND u.source_note_uid = n.uid \
                         DELETE u",
                    )
                    .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
                conn.execute(
                    &mut stmt,
                    vec![("vid", lbug::Value::String(vault_uid.to_string()))],
                )
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
                Ok(())
            })();
            if let Err(e) = uwl_result {
                tracing::trace!("delete_vault_cascade: UnresolvedWikilink delete skipped: {e}");
            }
        }

        // 6. Delete all Note nodes (DETACH removes VAULT_HAS_NOTE, NOTE_TAGGED_WITH,
        //    PROJECT_INCLUDES_NOTE, and any incoming/outgoing wikilink edges).
        exec_params(
            conn,
            "MATCH (n:Note {vault_uid: $vid}) DETACH DELETE n",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        // 7. Delete Tag nodes belonging to this vault.
        exec_params(
            conn,
            "MATCH (t:Tag {vault_uid: $vid}) DETACH DELETE t",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        // 8. Delete the Vault node itself.
        exec_params(
            conn,
            "MATCH (v:Vault {uid: $vid}) DETACH DELETE v",
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        )?;

        Ok(DeleteVaultCascadeOutcome {
            notes_deleted: count,
            changed,
        })
    }

    /// nw-678: replace the PROJECT_INCLUDES_REPO edges of every project in
    /// `projects` with `edges` (`(project_uid, repo_uid)`), in one
    /// transaction. Returns whether anything changed.
    /// nw-678: the PROJECT_INCLUDES_REPO edges of the projects in
    /// `projects`, as `(project_uid, repo_uid)`. Read-only.
    pub fn project_repo_edges_of(
        &self,
        projects: &[String],
    ) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        let rows = conn
            .query("MATCH (p:Project)-[:PROJECT_INCLUDES_REPO]->(r:Repo) RETURN p.uid, r.uid")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut existing = Vec::new();
        for row in rows {
            let project = crate::read::extract_string(&row, 0)?;
            if projects.contains(&project) {
                existing.push((project, crate::read::extract_string(&row, 1)?));
            }
        }
        Ok(existing)
    }

    /// nw-678: replace the PROJECT_INCLUDES_REPO edges of every project in
    /// `projects` with `edges`, in one transaction. Returns whether anything
    /// changed.
    pub fn replace_project_repo_edges(
        &self,
        projects: &[String],
        edges: &[(String, String)],
    ) -> Result<bool, StoreError> {
        let mut existing = self.project_repo_edges_of(projects)?;
        let mut desired = edges.to_vec();
        desired.sort();
        desired.dedup();
        existing.sort();
        if existing == desired {
            return Ok(false);
        }
        let conn = self.begin_transaction()?;
        let outcome = (|| -> Result<(), StoreError> {
            exec_params(
                &conn,
                "UNWIND $projects AS u \
                 MATCH (:Project {uid: u})-[r:PROJECT_INCLUDES_REPO]->() DELETE r",
                vec![(
                    "projects",
                    lbug::Value::List(
                        lbug::LogicalType::String,
                        projects
                            .iter()
                            .map(|uid| lbug::Value::String(uid.clone()))
                            .collect(),
                    ),
                )],
            )?;
            for (project, repo) in &desired {
                exec_params(
                    &conn,
                    "MATCH (p:Project {uid: $p}), (r:Repo {uid: $r}) \
                     CREATE (p)-[:PROJECT_INCLUDES_REPO {confidence: 1.0}]->(r)",
                    vec![
                        ("p", lbug::Value::String(project.clone())),
                        ("r", lbug::Value::String(repo.clone())),
                    ],
                )?;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                self.commit_transaction(&conn)?;
                Ok(true)
            }
            Err(error) => {
                if let Err(rollback) = self.rollback_transaction(&conn) {
                    tracing::warn!(%rollback, "PROJECT_INCLUDES_REPO rollback failed");
                }
                Err(error)
            }
        }
    }

    /// Insert REFERENCES_CODE edges from Note → Symbol on a caller-owned
    /// connection (normally inside `begin_transaction`). Each tuple is
    /// `(note_uid, symbol_uid, confidence, source)` where `source` is a short
    /// tag (`"name-match"`, `"code-block"`, `"annotation"`). Returns the number
    /// of statements executed.
    ///
    /// nw-668: set-based. This used to execute one `MATCH .. CREATE` per edge,
    /// and a note that mentions 100K symbol names is 100K statements — on a
    /// plain connection, 100K auto-commits, which is what held the vault
    /// watcher's write lease for 22 minutes. One `UNWIND $rows` statement per
    /// `CROSS_DOMAIN_ROWS_PER_STATEMENT` (10K) edges keeps the statement count
    /// independent of how many symbols a note mentions. Semantics are the
    /// per-edge statement's: a row whose note or symbol no longer exists
    /// matches nothing and creates nothing, rather than failing the batch
    /// (which `COPY` would).
    pub fn batch_insert_note_to_symbol_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str, f32, &str)],
    ) -> Result<usize, StoreError> {
        insert_references_code_rows_on(
            conn,
            "MATCH (a:Note {uid: r.src}) WITH a, r MATCH (b:Symbol {uid: r.dst}) \
             CREATE (a)-[:REFERENCES_CODE_NOTE_TO_SYMBOL \
             {confidence: r.conf, source: r.origin}]->(b)",
            edges,
        )
    }

    /// Section → Symbol twin of [`Self::batch_insert_note_to_symbol_edges_on`]
    /// (same row shape, same set-based statement, same count returned).
    pub fn batch_insert_section_to_symbol_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str, f32, &str)],
    ) -> Result<usize, StoreError> {
        insert_references_code_rows_on(
            conn,
            "MATCH (a:Section {uid: r.src}) WITH a, r MATCH (b:Symbol {uid: r.dst}) \
             CREATE (a)-[:REFERENCES_CODE_SECTION_TO_SYMBOL \
             {confidence: r.conf, source: r.origin}]->(b)",
            edges,
        )
    }

    /// Delete one changed relationship via a scalar primary-key lookup.
    pub fn delete_cross_domain_edge_on(
        conn: &crate::db::StoreConnection<'_>,
        from_note: bool,
        from: &str,
        to: &str,
        confidence: f32,
        source: &str,
    ) -> Result<usize, StoreError> {
        let query = if from_note {
            "MATCH (a:Note {uid: $src})-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->(b:Symbol {uid: $dst}) WHERE r.confidence = $confidence AND r.source = $source DELETE r"
        } else {
            "MATCH (a:Section {uid: $src})-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->(b:Symbol {uid: $dst}) WHERE r.confidence = $confidence AND r.source = $source DELETE r"
        };
        exec_params(
            conn,
            query,
            vec![
                ("src", lbug::Value::String(from.into())),
                ("dst", lbug::Value::String(to.into())),
                ("confidence", lbug::Value::Float(confidence)),
                ("source", lbug::Value::String(source.into())),
            ],
        )?;
        Ok(1)
    }

    /// Read one note's current sidecars on the replacing transaction. A scalar
    /// primary-key binding prevents the UNWIND/whole-graph cross product.
    pub fn cross_domain_edges_for_note_on(
        conn: &crate::db::StoreConnection<'_>,
        note_uid: &str,
    ) -> Result<Vec<(String, String, f32, String)>, StoreError> {
        Self::cross_domain_edge_reader_on(conn)?.read(note_uid)
    }

    /// Prepare once on the caller's transaction; each read retains only one
    /// note's old edges and continues to observe writes on that connection.
    pub fn cross_domain_edge_reader_on<'connection, 'database>(
        conn: &'connection crate::db::StoreConnection<'database>,
    ) -> Result<CrossDomainEdgeReader<'connection, 'database>, StoreError> {
        let prepare = |query| {
            let statement = conn
                .prepare(query)
                .map_err(|e| StoreError::Query(format!("prepare sidecar read: {e}")))?;
            #[cfg(test)]
            SIDECAR_READ_PREPARES.with(|count| count.set(count.get() + 1));
            Ok::<_, StoreError>(statement)
        };
        let [note_query, section_query] = [
            "MATCH (n:Note {uid: $uid})-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->(b:Symbol) RETURN n.uid, b.uid, r.confidence, r.source",
            "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_SECTION]->(s:Section)-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->(b:Symbol) RETURN s.uid, b.uid, r.confidence, r.source",
        ];
        Ok(CrossDomainEdgeReader {
            conn,
            statements: [prepare(note_query)?, prepare(section_query)?],
        })
    }

    /// Delete every REFERENCES_CODE edge originating from each note in
    /// `note_uids` or from any of its sections, on a caller-owned connection.
    /// Returns the number of statements executed: two, however many notes,
    /// sections or edges are involved.
    ///
    /// nw-668: this used to run one DELETE per SECTION after a section query,
    /// each auto-committed, so a failure part-way left a note half-deleted.
    /// Run it inside the same transaction as the inserts that replace the
    /// edges and a failure rolls back to the note's previous edges.
    pub fn delete_cross_domain_edges_for_notes_on(
        conn: &crate::db::StoreConnection<'_>,
        note_uids: &[&str],
    ) -> Result<usize, StoreError> {
        if note_uids.is_empty() {
            return Ok(0);
        }
        let uids = lbug::Value::List(
            lbug::LogicalType::String,
            note_uids
                .iter()
                .map(|uid| lbug::Value::String((*uid).to_string()))
                .collect(),
        );
        exec_params(
            conn,
            "UNWIND $uids AS u \
             MATCH (n:Note {uid: u})-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->() DELETE r",
            vec![("uids", uids.clone())],
        )?;
        exec_params(
            conn,
            "UNWIND $uids AS u \
             MATCH (n:Note {uid: u})-[:NOTE_HAS_SECTION]->(:Section)\
             -[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->() DELETE r",
            vec![("uids", uids)],
        )?;
        Ok(2)
    }

    /// Delete all Symbol nodes that belong to a specific file (matching both
    /// `repo_uid` AND `file_path`). Uses `DETACH DELETE` so all incident edges
    /// (CALLS, IMPORTS, EXTENDS_SYM, IMPLEMENTS_SYM, USES, ACCESSES, MEMBER_OF,
    /// FILE_HAS_SYMBOL, CROSS_REPO_LINK, REFERENCES_CODE_*) are automatically
    /// removed. Returns the UIDs of the deleted symbols.
    pub fn delete_symbols_in_file(
        &self,
        repo_uid: &str,
        file_path: &str,
    ) -> Result<Vec<String>, StoreError> {
        // A delete-only filesystem index does not insert any replacement
        // symbols, so it cannot rely on bulk_index_write to queue this scope.
        // Commit deletion and invalidation together, including standalone use.
        let conn = self.begin_transaction()?;
        let removed = Self::delete_symbols_in_file_on(&conn, repo_uid, file_path)?;
        Self::mark_regex_scope_dirty_on(&conn, repo_uid, false)?;
        self.commit_transaction(&conn)?;
        Ok(removed)
    }

    /// Delete symbols in a file using an externally-provided connection (for
    /// transaction batching), returning the UIDs that were removed.
    ///
    /// nw-204: this used to return only a count, which is why the index
    /// epilogue could not tombstone the embeddings of symbols it deleted —
    /// there was nothing to tombstone them BY. The UIDs are read in the same
    /// pass that previously counted them, so this costs no extra query; the
    /// result is bounded by the number of symbols in one file.
    ///
    /// The returned list is the RAW delete set and routinely contains UIDs that
    /// a re-index immediately re-inserts unchanged. It is not a dead set. See
    /// `GraphStore::tombstone_deleted_symbol_embeddings`, which differences it
    /// against the post-commit graph before anything is tombstoned.
    pub fn delete_symbols_in_file_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_path: &str,
    ) -> Result<Vec<String>, StoreError> {
        // LadybugDB does not support parameterized compound WHERE clauses.
        // Sanitize user-derived values by escaping single quotes.
        let safe_repo_uid = repo_uid.replace('\'', "\\'");
        let safe_file_path = file_path.replace('\'', "\\'");

        // Read the UIDs first, in the query that used to only count them.
        let uids: Vec<String> = {
            let rows = conn
                .query(&format!(
                    "MATCH (s:Symbol) WHERE s.repo_uid = '{safe_repo_uid}' AND s.file_path = '{safe_file_path}' RETURN s.uid"
                ))
                .map_err(|e| StoreError::Query(format!("list symbols in file: {e}")))?;
            rows.filter_map(|row| {
                row.first().and_then(|v| match v {
                    lbug::Value::String(uid) => Some(uid.clone()),
                    _ => None,
                })
            })
            .collect()
        };

        // UNCONDITIONAL, deliberately. This used to run under `count > 0` from a
        // `RETURN count(s)`; it now runs regardless of how many UIDs parsed out
        // of the row set above. Gating the delete on the parsed list would make
        // deletion depend on every row decoding as a String — a row that did
        // not would silently leave symbols behind, turning a decode quirk into
        // a data bug. The statement is a no-op when nothing matches.
        conn.query(&format!(
            "MATCH (s:Symbol) WHERE s.repo_uid = '{safe_repo_uid}' AND s.file_path = '{safe_file_path}' DETACH DELETE s"
        ))
        .map_err(|e| StoreError::Query(format!("delete symbols in file: {e}")))?;

        Ok(uids)
    }

    /// Delete all resolved (semantic) edges originating from symbols in a
    /// specific file. Used by incremental resolution to clear stale edges
    /// before re-resolving affected files.
    ///
    /// Edge types deleted: CALLS, IMPORTS, EXTENDS_SYM, IMPLEMENTS_SYM,
    /// INCLUDES_SYM, USES, ACCESSES, MEMBER_OF.
    pub fn delete_resolved_edges_for_file(
        &self,
        repo_uid: &str,
        file_path: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::delete_resolved_edges_for_file_on(&conn, repo_uid, file_path)
    }

    /// Clear function CALLS and parser-proven PHP static-method CALLS for an
    /// explicit source-file set in the caller's transaction. Ordinary instance
    /// methods and constructors retain their edges. The only caller supplies
    /// PHP peer files; canonical compact evidence JSON distinguishes static calls.
    pub fn delete_function_calls_for_files_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_paths: &[&str],
    ) -> Result<(), StoreError> {
        if file_paths.is_empty() {
            return Ok(());
        }
        exec_params(
            conn,
            "MATCH (s:Symbol)-[r:CALLS]->(t:Symbol) WHERE s.repo_uid = $repo AND s.file_path IN $paths AND (t.kind = $kind OR r.evidence CONTAINS $static_kind) DELETE r",
            vec![
                ("repo", repo_uid.to_string().into()),
                (
                    "paths",
                    lbug::Value::List(
                        lbug::LogicalType::String,
                        file_paths
                            .iter()
                            .map(|p| lbug::Value::String((*p).to_string()))
                            .collect(),
                    ),
                ),
                (
                    "kind",
                    nestweaver_schema::SymbolKind::Function.to_string().into(),
                ),
                (
                    "static_kind",
                    r#""kind":"php_static_method""#.to_string().into(),
                ),
            ],
        )
    }

    /// Replace same-package fallback calls for the explicitly verified source
    /// files in the caller's transaction. A stronger surviving relationship
    /// for the same pair retains its evidence and prevents a duplicate edge.
    pub fn replace_same_package_calls_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_paths: &[&str],
        edges: &[ResolvedEdge],
    ) -> Result<(), StoreError> {
        if file_paths.is_empty() {
            return Ok(());
        }
        exec_params(
            conn,
            "MATCH (s:Symbol)-[r:CALLS]->(:Symbol) \
             WHERE s.repo_uid = $repo AND s.file_path IN $paths \
             AND (r.evidence CONTAINS $unique OR r.evidence CONTAINS $ambiguous) DELETE r",
            vec![
                ("repo", repo_uid.to_string().into()),
                ("paths", string_list(file_paths)),
                ("unique", r#""kind":"same_package""#.to_string().into()),
                (
                    "ambiguous",
                    r#""kind":"same_package_ambiguous""#.to_string().into(),
                ),
            ],
        )?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut stmt = conn
            .prepare(
                "MATCH (s:Symbol {uid: $src}), (t:Symbol {uid: $tgt}) \
                 MERGE (s)-[r:CALLS]->(t) \
                 ON CREATE SET r.confidence = $confidence, r.evidence = $evidence",
            )
            .map_err(|e| StoreError::Query(format!("prepare same-package CALLS: {e}")))?;
        for edge in edges {
            let evidence = serde_json::to_string(&edge.evidence)
                .map_err(|e| StoreError::Query(format!("serialize same-package CALLS: {e}")))?;
            conn.execute(
                &mut stmt,
                vec![
                    ("src", edge.source_uid.clone().into()),
                    ("tgt", edge.target_uid.clone().into()),
                    (
                        "confidence",
                        lbug::Value::Double(f64::from(edge.confidence)),
                    ),
                    ("evidence", evidence.into()),
                ],
            )
            .map_err(|e| StoreError::Query(format!("insert same-package CALLS: {e}")))?;
        }
        Ok(())
    }

    /// [`Self::delete_resolved_edges_for_file`] on a caller-held connection,
    /// so a write transaction (a code watcher batch) clears and re-inserts a
    /// file's resolved edges atomically.
    pub fn delete_resolved_edges_for_file_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_path: &str,
    ) -> Result<(), StoreError> {
        // LadybugDB does not support `type(e) IN [...]`, so we issue one
        // DELETE per relationship type. Each query is cheap because the
        // WHERE clause narrows to a single file's symbols.
        for rel in RESOLVED_SOURCE_EDGE_TYPES {
            // The rel type must be interpolated (LadybugDB doesn't support
            // parameterized relationship types), but the WHERE values are
            // parameterized to avoid injection.
            let query = format!(
                "MATCH (s:Symbol)-[r:{rel}]->() \
                 WHERE s.repo_uid = $repo AND s.file_path = $path \
                 DELETE r"
            );
            exec_params(
                conn,
                &query,
                vec![
                    ("repo", lbug::Value::String(repo_uid.to_string())),
                    ("path", lbug::Value::String(file_path.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("delete {rel} edges for file: {e}")))?;
        }
        Ok(())
    }

    /// Clear semantic edges for an explicit set of source files in the
    /// caller's transaction. Use one statement per relationship type rather
    /// than one per file and type. Incoming edges from outside the set
    /// remain untouched.
    pub fn delete_resolved_edges_for_files_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_paths: &[&str],
    ) -> Result<(), StoreError> {
        if file_paths.is_empty() {
            return Ok(());
        }
        for rel in RESOLVED_SOURCE_EDGE_TYPES {
            let query = format!(
                "MATCH (s:Symbol)-[r:{rel}]->() \
                 WHERE s.repo_uid = $repo AND s.file_path IN $paths \
                 DELETE r"
            );
            exec_params(
                conn,
                &query,
                vec![
                    ("repo", repo_uid.to_string().into()),
                    ("paths", string_list(file_paths)),
                ],
            )
            .map_err(|e| StoreError::Query(format!("delete {rel} edges for files: {e}")))?;
        }
        Ok(())
    }

    /// Replace or remove graph nodes for an explicit set of files, retaining
    /// their prior symbol UIDs for post-publication embedding reconciliation.
    pub fn delete_repo_file_set_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_paths: &[&str],
        file_uids: &[&str],
    ) -> Result<Vec<String>, StoreError> {
        if file_paths.is_empty() {
            return Ok(Vec::new());
        }
        let predicate = "MATCH (s:Symbol) WHERE s.repo_uid = $repo AND s.file_path IN $paths";
        let params = || {
            vec![
                ("repo", repo_uid.to_string().into()),
                ("paths", string_list(file_paths)),
            ]
        };
        let uids = Self::symbol_uids_for_files_on(conn, repo_uid, file_paths)?;
        exec_params(conn, &format!("{predicate} DETACH DELETE s"), params())?;
        exec_params(
            conn,
            "MATCH (f:File) WHERE f.repo_uid = $repo AND f.uid IN $uids DETACH DELETE f",
            vec![
                ("repo", repo_uid.to_string().into()),
                ("uids", string_list(file_uids)),
            ],
        )?;
        Ok(uids.into_iter().collect())
    }

    /// Delete all resolved (semantic) edges originating from symbols in a
    /// repo. Used when full (unfiltered) resolution runs: every resolved
    /// edge is about to be re-created, so the stale set must be cleared
    /// repo-wide or the edges accumulate as duplicates.
    ///
    /// Edge types deleted: CALLS, IMPORTS, EXTENDS_SYM, IMPLEMENTS_SYM,
    /// INCLUDES_SYM, USES, ACCESSES, MEMBER_OF — deliberately the same list
    /// as [`Self::delete_resolved_edges_for_file`], so "resolved edge" has
    /// one definition across both helpers. CROSS_REPO_LINK is NOT included:
    /// it is outside the per-file clear's list today, and the duplication
    /// vector this helper guards (an empty resolution-deps sidecar forcing
    /// an unfiltered re-resolution) routes through `bulk_reindex_write`,
    /// whose DETACH DELETE of the repo's symbols already removes every
    /// incident edge including CROSS_REPO_LINK before
    /// `infer_cross_repo_call_edges` re-creates them. The re-CREATE-on-every
    /// -run semantics of cross-repo inference on other paths are unchanged
    /// here and are covered by the merge/uniqueness defense, not this
    /// clear.
    pub fn delete_resolved_edges_for_repo(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::delete_resolved_edges_for_repo_on(&conn, repo_uid)
    }

    /// [`Self::delete_resolved_edges_for_repo`] on a caller-held connection.
    pub fn delete_resolved_edges_for_repo_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        // Same one-DELETE-per-rel-type pattern as the per-file variant;
        // the WHERE clause is scoped to the repo instead of a single file.
        for rel in RESOLVED_SOURCE_EDGE_TYPES {
            let query = format!(
                "MATCH (s:Symbol)-[r:{rel}]->() \
                 WHERE s.repo_uid = $repo \
                 DELETE r"
            );
            exec_params(
                conn,
                &query,
                vec![("repo", lbug::Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("delete {rel} edges for repo: {e}")))?;
        }
        Ok(())
    }

    /// Delete a File node by its UID using `DETACH DELETE`, which removes all
    /// incident edges (REPO_HAS_FILE, FILE_HAS_SYMBOL) automatically.
    pub fn delete_file_node(&self, file_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::delete_file_node_on(&conn, file_uid)
    }

    /// Delete a File node using an externally-provided connection (for transaction batching).
    pub fn delete_file_node_on(
        conn: &crate::db::StoreConnection<'_>,
        file_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (f:File {uid: $uid}) DETACH DELETE f",
            vec![("uid", lbug::Value::String(file_uid.to_string()))],
        )
    }

    // nw-206: `update_symbol_file_paths` / `_on` were REMOVED here, not merely
    // orphaned. They rewrote a Symbol's `file_path` while KEEPING its UID —
    // but `symbol_uid` hashes the file path, so every row they produced had a
    // UID that disagreed with its own `file_path`, an inconsistency nothing
    // downstream expected. Their only caller was the incremental index's
    // rename arm, where the rows were deleted two statements later and
    // re-created from the parse, so they preserved nothing; and their per-row
    // CREATE poisoned the bulk `COPY Symbol` that followed in the same
    // transaction, failing the whole incremental index on any parseable
    // rename. A rename re-keys symbols; delete and re-insert them.

    /// nw-678: the projects a repo is a member of, as `(project_uid,
    /// confidence)`, read before a Repo node is re-created.
    fn project_repo_memberships_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        let mut stmt = conn
            .prepare(
                "MATCH (p:Project)-[e:PROJECT_INCLUDES_REPO]->(r:Repo {uid: $uid}) \
                 RETURN p.uid, e.confidence",
            )
            .map_err(|e| StoreError::Query(format!("prepare project membership: {e}")))?;
        let rows = conn
            .execute(
                &mut stmt,
                vec![("uid", lbug::Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("read project membership: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            let project = crate::read::extract_string(&row, 0)?;
            let confidence = match row.get(1) {
                Some(lbug::Value::Float(value)) => f64::from(*value),
                Some(lbug::Value::Double(value)) => *value,
                _ => 1.0,
            };
            out.push((project, confidence));
        }
        Ok(out)
    }

    /// nw-678: re-attach memberships read by
    /// [`Self::project_repo_memberships_on`] to the re-created Repo node.
    fn restore_project_repo_memberships_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        memberships: &[(String, f64)],
    ) -> Result<(), StoreError> {
        for (project, confidence) in memberships {
            exec_params(
                conn,
                "MATCH (p:Project {uid: $p}), (r:Repo {uid: $r}) \
                 CREATE (p)-[:PROJECT_INCLUDES_REPO {confidence: $c}]->(r)",
                vec![
                    ("p", lbug::Value::String(project.clone())),
                    ("r", lbug::Value::String(repo_uid.to_string())),
                    ("c", lbug::Value::Double(*confidence)),
                ],
            )?;
        }
        Ok(())
    }

    /// Update the `indexed_sha` field of a Repo node.
    pub fn update_repo_sha(&self, repo_uid: &str, new_sha: &str) -> Result<(), StoreError> {
        let txn = self.begin_transaction()?;
        Self::update_repo_sha_on(&txn, repo_uid, new_sha)?;
        self.commit_transaction(&txn)?;
        Ok(())
    }

    /// Update the `indexed_sha` field using an externally-provided connection
    /// (for transaction batching). Does NOT begin/commit its own transaction.
    pub fn update_repo_sha_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        new_sha: &str,
    ) -> Result<(), StoreError> {
        let cols = "r.uid, r.url, r.indexed_sha, r.staleness_commits_behind, r.instance_id, \
                    r.name, r.root_path";
        let rows: Vec<_> = conn
            .query(&format!(
                "MATCH (r:Repo {{uid: '{}'}}) RETURN {cols}",
                repo_uid.replace('\'', "''"),
            ))
            .map_err(|e| StoreError::Query(format!("query repo: {e}")))?
            .collect();

        let row = rows.into_iter().next().ok_or(StoreError::NotFound)?;

        let uid = match row.first() {
            Some(lbug::Value::String(s)) => s.clone(),
            _ => return Err(StoreError::Query("repo uid missing".to_string())),
        };
        let url = match row.get(1) {
            Some(lbug::Value::String(s)) => s.clone(),
            _ => return Err(StoreError::Query("repo url missing".to_string())),
        };
        let staleness = match row.get(3) {
            Some(lbug::Value::Int64(n)) => *n,
            _ => 0,
        };
        let instance_id = match row.get(4) {
            Some(lbug::Value::String(s)) => s.clone(),
            _ => return Err(StoreError::Query("repo instance_id missing".to_string())),
        };
        let name = match row.get(5) {
            Some(lbug::Value::String(s)) if !s.is_empty() => s.clone(),
            _ => String::new(),
        };
        let root_path = match row.get(6) {
            Some(lbug::Value::String(s)) if !s.is_empty() => s.clone(),
            _ => String::new(),
        };

        // nw-678: the DETACH DELETE below would drop the repo's project
        // membership; carry it across the re-create.
        let membership = Self::project_repo_memberships_on(conn, &uid)?;
        exec_params(
            conn,
            "MATCH (r:Repo {uid: $uid}) DETACH DELETE r",
            vec![("uid", lbug::Value::String(uid.clone()))],
        )?;

        exec_params(
            conn,
            "CREATE (:Repo {uid: $uid, url: $url, indexed_sha: $sha, \
             staleness_commits_behind: $scb, instance_id: $iid, name: $name, \
             root_path: $root_path})",
            vec![
                ("uid", lbug::Value::String(uid.clone())),
                ("url", lbug::Value::String(url)),
                ("sha", lbug::Value::String(new_sha.to_string())),
                ("scb", lbug::Value::Int64(staleness)),
                ("iid", lbug::Value::String(instance_id)),
                ("name", lbug::Value::String(name)),
                ("root_path", lbug::Value::String(root_path)),
            ],
        )?;
        Self::restore_project_repo_memberships_on(conn, &uid, &membership)?;

        Ok(())
    }

    /// Mark a committed source delta without replacing the Repo node.
    /// Its file links and project memberships remain valid for unchanged files.
    pub fn update_repo_source_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        indexed_sha: &str,
        root_path: Option<&str>,
    ) -> Result<(), StoreError> {
        let mut params = vec![
            ("uid", lbug::Value::String(repo_uid.to_string())),
            ("sha", lbug::Value::String(indexed_sha.to_string())),
        ];
        let query = if let Some(root_path) = root_path {
            params.push(("root", lbug::Value::String(root_path.to_string())));
            "MATCH (r:Repo {uid: $uid}) SET r.indexed_sha = $sha, r.root_path = $root"
        } else {
            "MATCH (r:Repo {uid: $uid}) SET r.indexed_sha = $sha"
        };
        exec_params(conn, query, params)
    }

    /// Update the `root_path` field of a Repo node, leaving every other
    /// field (including the identity `url`) untouched. Used at index time
    /// to keep the on-disk location current for pre-existing rows.
    ///
    /// Follows the established read → DETACH DELETE → CREATE pattern
    /// (see `update_repo_sha`).
    pub fn update_repo_root_path(&self, repo_uid: &str, root_path: &str) -> Result<(), StoreError> {
        let txn = self.begin_transaction()?;
        {
            let conn = &txn;
            let cols = "r.uid, r.url, r.indexed_sha, r.staleness_commits_behind, \
                        r.instance_id, r.name";
            let rows: Vec<_> = conn
                .query(&format!(
                    "MATCH (r:Repo {{uid: '{}'}}) RETURN {cols}",
                    repo_uid.replace('\'', "''"),
                ))
                .map_err(|e| StoreError::Query(format!("query repo: {e}")))?
                .collect();

            let row = rows.into_iter().next().ok_or(StoreError::NotFound)?;

            let uid = match row.first() {
                Some(lbug::Value::String(s)) => s.clone(),
                _ => return Err(StoreError::Query("repo uid missing".to_string())),
            };
            let url = match row.get(1) {
                Some(lbug::Value::String(s)) => s.clone(),
                _ => return Err(StoreError::Query("repo url missing".to_string())),
            };
            let sha = match row.get(2) {
                Some(lbug::Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let staleness = match row.get(3) {
                Some(lbug::Value::Int64(n)) => *n,
                _ => 0,
            };
            let instance_id = match row.get(4) {
                Some(lbug::Value::String(s)) => s.clone(),
                _ => return Err(StoreError::Query("repo instance_id missing".to_string())),
            };
            let name = match row.get(5) {
                Some(lbug::Value::String(s)) if !s.is_empty() => s.clone(),
                _ => String::new(),
            };

            // nw-678: see `update_repo_sha_on`.
            let membership = Self::project_repo_memberships_on(conn, &uid)?;
            exec_params(
                conn,
                "MATCH (r:Repo {uid: $uid}) DETACH DELETE r",
                vec![("uid", lbug::Value::String(uid.clone()))],
            )?;

            exec_params(
                conn,
                "CREATE (:Repo {uid: $uid, url: $url, indexed_sha: $sha, \
                 staleness_commits_behind: $scb, instance_id: $iid, name: $name, \
                 root_path: $root_path})",
                vec![
                    ("uid", lbug::Value::String(uid.clone())),
                    ("url", lbug::Value::String(url)),
                    ("sha", lbug::Value::String(sha)),
                    ("scb", lbug::Value::Int64(staleness)),
                    ("iid", lbug::Value::String(instance_id)),
                    ("name", lbug::Value::String(name)),
                    ("root_path", lbug::Value::String(root_path.to_string())),
                ],
            )?;
            Self::restore_project_repo_memberships_on(conn, &uid, &membership)?;
        }
        self.commit_transaction(&txn)?;
        Ok(())
    }

    /// Update the `embedding` field of a Note node.
    ///
    /// Persist a Note embedding to the sidecar `EmbeddingIndex`.
    ///
    /// The embedding is added to the in-memory index and immediately flushed
    /// to disk. For batch operations, prefer `add_embedding` +
    /// `flush_embedding_index` to avoid O(n^2) writes.
    pub fn update_note_embedding(&self, uid: &str, embedding: &[f32]) -> Result<(), StoreError> {
        self.require_verified_embedding_identity()?;
        // A dimension-guard rejection is logged by the index; nothing was
        // inserted, so skip the flush.
        if self.add_embedding(uid, embedding.to_vec()) {
            self.flush_embedding_index()?;
        }
        Ok(())
    }

    /// Persist a Heading embedding to the sidecar `EmbeddingIndex`.
    ///
    /// The embedding is added to the in-memory index and immediately flushed
    /// to disk. For batch operations, prefer `add_embedding` +
    /// `flush_embedding_index` to avoid O(n^2) writes.
    pub fn update_heading_embedding(&self, uid: &str, embedding: &[f32]) -> Result<(), StoreError> {
        self.require_verified_embedding_identity()?;
        if self.add_embedding(uid, embedding.to_vec()) {
            self.flush_embedding_index()?;
        }
        Ok(())
    }

    /// Persist a Symbol embedding to the sidecar `EmbeddingIndex`.
    ///
    /// The embedding is added to the in-memory index and immediately flushed
    /// to disk. For batch operations, prefer `add_embedding` +
    /// `flush_embedding_index` to avoid O(n^2) writes.
    pub fn update_symbol_embedding(&self, uid: &str, embedding: &[f32]) -> Result<(), StoreError> {
        self.require_verified_embedding_identity()?;
        if self.add_embedding(uid, embedding.to_vec()) {
            self.flush_embedding_index()?;
        }
        Ok(())
    }

    /// Bulk-delete all Symbol and File nodes belonging to `repo_uid` using two
    /// DETACH DELETE queries instead of one per file. Called by `delete_repo_all_data`
    /// before a forced full re-index. `DETACH DELETE` removes all incident edges
    /// (FILE_HAS_SYMBOL, REPO_HAS_FILE, CALLS, IMPORTS, etc.) automatically.
    ///
    /// Returns `(file_count, symbol_count)` for logging.
    pub fn delete_repo_cascade_with_outcome(
        &self,
        repo_uid: &str,
    ) -> Result<MutationOutcome<DeleteRepoCascadeOutcome>, StoreError> {
        self.delete_repo_cascade_with_outcome_inner(repo_uid, RepoCascadeFaults::default())
    }

    #[cfg(test)]
    fn delete_repo_cascade_with_outcome_and_faults(
        &self,
        repo_uid: &str,
        faults: RepoCascadeFaults,
    ) -> Result<MutationOutcome<DeleteRepoCascadeOutcome>, StoreError> {
        self.delete_repo_cascade_with_outcome_inner(repo_uid, faults)
    }

    fn delete_repo_cascade_with_outcome_inner(
        &self,
        repo_uid: &str,
        faults: RepoCascadeFaults,
    ) -> Result<MutationOutcome<DeleteRepoCascadeOutcome>, StoreError> {
        let before = self.repo_deletion_snapshot(repo_uid)?;
        if before.is_empty() {
            return Ok(MutationOutcome {
                disposition: MutationDisposition::ConfirmedNoChange,
                confirmed_changed: false,
                value: Self::repo_delete_value(repo_uid, &before, &before),
                primary_failure: None,
                mutation_warnings: Vec::new(),
            });
        }

        let mut mutation_warnings = Vec::new();
        let bulk = (|| {
            let conn = self.begin_transaction()?;
            let mutation = Self::bulk_delete_repo_files_and_symbols_on(&conn, repo_uid);
            let counts = match mutation {
                // This path reports counts only; the deleted UIDs matter to
                // the re-index epilogue, not to fault-injection bookkeeping.
                Ok((file_count, symbol_count, _)) => (file_count, symbol_count),
                Err(error) => {
                    let rollback = self.rollback_transaction(&conn);
                    return Err(match rollback {
                        Ok(()) => error,
                        Err(rollback) => StoreError::Query(format!(
                            "{error}; Repo bulk rollback failed: {rollback}"
                        )),
                    });
                }
            };
            Self::mark_regex_scope_dirty_on(&conn, repo_uid, true)?;
            self.commit_transaction(&conn).and_then(|()| {
                if faults.bulk_commit_after {
                    Err(StoreError::Query(
                        "injected Repo bulk commit acknowledgement failure".to_string(),
                    ))
                } else {
                    Ok(counts)
                }
            })
        })();

        let bulk_confirmed_changed = !before.file_uids.is_empty() || !before.symbol_uids.is_empty();
        if let Err(primary) = bulk {
            let after = match self.repo_deletion_probe(repo_uid, faults) {
                Ok(after) => after,
                Err(probe) => {
                    return Ok(MutationOutcome {
                        disposition: MutationDisposition::Ambiguous,
                        confirmed_changed: false,
                        value: DeleteRepoCascadeOutcome {
                            repo_uid: repo_uid.to_string(),
                            files_deleted: 0,
                            symbols_deleted: 0,
                        },
                        primary_failure: Some(MutationFailure::new(
                            "repo-bulk-delete",
                            format!("{primary}; exact Repo liveness probe failed: {probe}"),
                        )),
                        mutation_warnings,
                    });
                }
            };
            let other_unchanged = after.repo_uids == before.repo_uids
                && after.service_uids == before.service_uids
                && after.contract_uids == before.contract_uids;
            let bulk_live =
                after.file_uids == before.file_uids && after.symbol_uids == before.symbol_uids;
            let bulk_absent = after.file_uids.is_empty() && after.symbol_uids.is_empty();
            if other_unchanged && bulk_live {
                return Err(StoreError::Query(format!(
                    "{primary}; exact Repo File/Symbol snapshot remained live"
                )));
            }
            if other_unchanged && bulk_absent {
                mutation_warnings.push(MutationFailure::new("repo-bulk-delete", primary));
            } else {
                return Ok(MutationOutcome {
                    disposition: MutationDisposition::Ambiguous,
                    confirmed_changed: false,
                    value: Self::repo_delete_value(repo_uid, &before, &after),
                    primary_failure: Some(MutationFailure::new(
                        "repo-bulk-delete",
                        format!(
                            "{primary}; exact atomic File/Symbol snapshot was mixed or other Repo rows changed"
                        ),
                    )),
                    mutation_warnings,
                });
            }
        }

        if faults.after_bulk {
            return self.classify_repo_attempt_error(
                repo_uid,
                &before,
                StoreError::Query("injected failure after committed Repo bulk delete".to_string()),
                bulk_confirmed_changed,
                mutation_warnings,
                faults,
            );
        }

        if let Err(primary) = self.clear_repo_derived_nodes_strict(repo_uid) {
            return self.classify_repo_attempt_error(
                repo_uid,
                &before,
                primary,
                bulk_confirmed_changed,
                mutation_warnings,
                faults,
            );
        }

        let child_confirmed_changed = bulk_confirmed_changed
            || !before.service_uids.is_empty()
            || !before.contract_uids.is_empty();

        if faults.before_root {
            return self.classify_repo_attempt_error(
                repo_uid,
                &before,
                StoreError::Query("injected failure before Repo root delete".to_string()),
                child_confirmed_changed,
                mutation_warnings,
                faults,
            );
        }

        let root_delete = self.delete_repo_node(repo_uid).and_then(|()| {
            if faults.root_ack_after {
                Err(StoreError::Query(
                    "injected Repo root delete acknowledgement failure".to_string(),
                ))
            } else {
                Ok(())
            }
        });
        if let Err(primary) = root_delete {
            return self.classify_repo_attempt_error(
                repo_uid,
                &before,
                primary,
                child_confirmed_changed,
                mutation_warnings,
                faults,
            );
        }

        Ok(MutationOutcome {
            disposition: MutationDisposition::CommittedComplete,
            confirmed_changed: true,
            value: DeleteRepoCascadeOutcome {
                repo_uid: repo_uid.to_string(),
                files_deleted: before.file_uids.len(),
                symbols_deleted: before.symbol_uids.len(),
            },
            primary_failure: None,
            mutation_warnings,
        })
    }

    fn classify_repo_attempt_error(
        &self,
        repo_uid: &str,
        before: &RepoDeletionSnapshot,
        primary: StoreError,
        known_changed: bool,
        mutation_warnings: Vec<MutationFailure>,
        faults: RepoCascadeFaults,
    ) -> Result<MutationOutcome<DeleteRepoCascadeOutcome>, StoreError> {
        let after = match self.repo_deletion_probe(repo_uid, faults) {
            Ok(after) => after,
            Err(probe) => {
                return Ok(MutationOutcome {
                    disposition: MutationDisposition::Ambiguous,
                    confirmed_changed: known_changed,
                    value: DeleteRepoCascadeOutcome {
                        repo_uid: repo_uid.to_string(),
                        files_deleted: usize::from(known_changed) * before.file_uids.len(),
                        symbols_deleted: usize::from(known_changed) * before.symbol_uids.len(),
                    },
                    primary_failure: Some(MutationFailure::new(
                        "repo-delete",
                        format!("{primary}; exact Repo liveness probe failed: {probe}"),
                    )),
                    mutation_warnings,
                });
            }
        };
        if after == *before && !known_changed {
            return Err(StoreError::Query(format!(
                "{primary}; exact Repo snapshot remained live"
            )));
        }
        if !after.is_subset_of(before) {
            return Ok(MutationOutcome {
                disposition: MutationDisposition::Ambiguous,
                confirmed_changed: known_changed,
                value: Self::repo_delete_value(repo_uid, before, &after),
                primary_failure: Some(MutationFailure::new(
                    "repo-delete",
                    format!("{primary}; exact Repo probe observed unexpected rows"),
                )),
                mutation_warnings,
            });
        }
        if after.is_empty() {
            let mut mutation_warnings = mutation_warnings;
            mutation_warnings.push(MutationFailure::new("repo-delete", primary));
            return Ok(MutationOutcome {
                disposition: MutationDisposition::CommittedComplete,
                confirmed_changed: true,
                value: Self::repo_delete_value(repo_uid, before, &after),
                primary_failure: None,
                mutation_warnings,
            });
        }
        Ok(MutationOutcome {
            disposition: MutationDisposition::CommittedPartial,
            confirmed_changed: true,
            value: Self::repo_delete_value(repo_uid, before, &after),
            primary_failure: Some(MutationFailure::new("repo-delete", primary)),
            mutation_warnings,
        })
    }

    fn repo_deletion_probe(
        &self,
        repo_uid: &str,
        faults: RepoCascadeFaults,
    ) -> Result<RepoDeletionSnapshot, StoreError> {
        if faults.probe {
            Err(StoreError::Query(
                "injected Repo liveness probe failure".to_string(),
            ))
        } else {
            self.repo_deletion_snapshot(repo_uid)
        }
    }

    fn repo_deletion_snapshot(&self, repo_uid: &str) -> Result<RepoDeletionSnapshot, StoreError> {
        let conn = self.conn()?;
        Ok(RepoDeletionSnapshot {
            repo_uids: Self::exact_uids_on(
                &conn,
                "MATCH (r:Repo) WHERE r.uid = $scope RETURN r.uid",
                "scope",
                repo_uid,
                "Repo",
            )?,
            file_uids: Self::exact_uids_on(
                &conn,
                "MATCH (f:File) WHERE f.repo_uid = $scope RETURN f.uid",
                "scope",
                repo_uid,
                "File",
            )?,
            symbol_uids: Self::exact_uids_on(
                &conn,
                "MATCH (s:Symbol) WHERE s.repo_uid = $scope RETURN s.uid",
                "scope",
                repo_uid,
                "Symbol",
            )?,
            service_uids: Self::exact_uids_on(
                &conn,
                "MATCH (s:Service) WHERE s.repo_uid = $scope RETURN s.uid",
                "scope",
                repo_uid,
                "Service",
            )?,
            contract_uids: Self::exact_uids_on(
                &conn,
                "MATCH (c:Contract) WHERE c.repo_uid = $scope RETURN c.uid",
                "scope",
                repo_uid,
                "Contract",
            )?,
        })
    }

    fn repo_delete_value(
        repo_uid: &str,
        before: &RepoDeletionSnapshot,
        after: &RepoDeletionSnapshot,
    ) -> DeleteRepoCascadeOutcome {
        DeleteRepoCascadeOutcome {
            repo_uid: repo_uid.to_string(),
            files_deleted: before.file_uids.difference(&after.file_uids).count(),
            symbols_deleted: before.symbol_uids.difference(&after.symbol_uids).count(),
        }
    }

    fn clear_repo_derived_nodes_strict(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (s:Service {repo_uid: $uid}) DETACH DELETE s",
            vec![("uid", lbug::Value::String(repo_uid.to_string()))],
        )?;
        exec_params(
            &conn,
            "MATCH (c:Contract {repo_uid: $uid}) DETACH DELETE c",
            vec![("uid", lbug::Value::String(repo_uid.to_string()))],
        )
    }

    pub fn bulk_delete_repo_files_and_symbols(
        &self,
        repo_uid: &str,
    ) -> Result<(usize, usize), StoreError> {
        let conn = self.begin_transaction()?;
        let (file_count, symbol_count, _deleted_symbol_uids) =
            Self::bulk_delete_repo_files_and_symbols_on(&conn, repo_uid)?;
        self.commit_transaction(&conn)?;
        Ok((file_count, symbol_count))
    }

    /// Like [`bulk_delete_repo_files_and_symbols`](Self::bulk_delete_repo_files_and_symbols)
    /// but operates on an existing connection/transaction.
    //
    // Cost note: the DETACH DELETEs below are quadratic in node DEGREE —
    // Θ(Σ_v deg(v)² + Σ_(u→v) deg_bwd(v)) — so repos with a high-degree hub
    // (e.g. a Service holding ~87k SERVICE_HAS_SYMBOL edges) dominate removal
    // time. Incident-profile readings of a full node-group scan / O(n²) in
    // relationships deleted are refuted; see benches/remove_repo_benchmarks.rs
    // for the regression benchmark and the full refuted-claims record.
    /// Returns `(file_count, symbol_count, deleted_symbol_uids)`.
    pub fn bulk_delete_repo_files_and_symbols_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(usize, usize, Vec<String>), StoreError> {
        let rid = lbug::Value::String(repo_uid.to_string());

        // Collect the UIDS, not just a count. nw-204: the caller needs to know
        // WHICH symbols went away so the epilogue can tombstone the embeddings
        // of the ones that do not come back. Returning only a count made the
        // whole-repo re-index path silently skip tombstoning entirely, which is
        // the exact leak nw-204 set out to close, on the path its own commit
        // message listed as covered.
        let deleted_symbol_uids: Vec<String> = {
            let mut stmt = conn
                .prepare("MATCH (s:Symbol) WHERE s.repo_uid = $rid RETURN s.uid")
                .map_err(|e| StoreError::Query(format!("prepare list symbols: {e}")))?;
            let rows = conn
                .execute(&mut stmt, vec![("rid", rid.clone())])
                .map_err(|e| StoreError::Query(format!("list symbols: {e}")))?;
            rows.filter_map(|row| {
                row.first().and_then(|v| match v {
                    lbug::Value::String(uid) => Some(uid.clone()),
                    _ => None,
                })
            })
            .collect()
        };
        let sym_count = deleted_symbol_uids.len();
        let file_count: usize = {
            let mut stmt = conn
                .prepare("MATCH (f:File) WHERE f.repo_uid = $rid RETURN count(f)")
                .map_err(|e| StoreError::Query(format!("prepare count files: {e}")))?;
            let rows = conn
                .execute(&mut stmt, vec![("rid", rid.clone())])
                .map_err(|e| StoreError::Query(format!("count files: {e}")))?;
            rows.filter_map(|row| {
                row.first().and_then(|v| match v {
                    lbug::Value::Int64(n) => Some(*n as usize),
                    _ => None,
                })
            })
            .next()
            .unwrap_or(0)
        };

        let mut stmt = conn
            .prepare("MATCH (s:Symbol) WHERE s.repo_uid = $rid DETACH DELETE s")
            .map_err(|e| StoreError::Query(format!("prepare delete symbols: {e}")))?;
        conn.execute(&mut stmt, vec![("rid", rid.clone())])
            .map_err(|e| StoreError::Query(format!("bulk delete symbols: {e}")))?;

        let mut stmt = conn
            .prepare("MATCH (f:File) WHERE f.repo_uid = $rid DETACH DELETE f")
            .map_err(|e| StoreError::Query(format!("prepare delete files: {e}")))?;
        conn.execute(&mut stmt, vec![("rid", rid)])
            .map_err(|e| StoreError::Query(format!("bulk delete files: {e}")))?;

        Ok((file_count, sym_count, deleted_symbol_uids))
    }

    /// Delete a Repo node (and its REPO_HAS_FILE edges) by UID.
    pub fn delete_repo_node(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        Self::clear_repo_resolver_inputs_on(&conn, repo_uid)?;
        Self::set_repo_directory_provenance_on(&conn, repo_uid, None)?;
        exec_params(
            &conn,
            "MATCH (r:Repo {uid: $uid}) DETACH DELETE r",
            vec![("uid", lbug::Value::String(repo_uid.to_string()))],
        )?;
        self.commit_transaction(&conn)
    }

    /// Delete all repo-scoped graph nodes that are NOT keyed off a stable,
    /// re-derivable UID and therefore would collide on a forced full re-index.
    ///
    /// `bulk_index_write` plain-`CREATE`s `Service` nodes (whose UID is derived
    /// from `repo_uid` + directory), and the contracts pass creates `Contract`
    /// nodes. Re-running `index --force` regenerates the same UIDs, so without
    /// clearing them first the second run trips LadybugDB's primary-key
    /// uniqueness constraint (`Found duplicated primary key value svc:...`).
    ///
    /// `DETACH DELETE` also removes incident `SERVICE_HAS_SYMBOL`,
    /// `IMPLEMENTS_CONTRACT`, and `SUPERSEDES`/`DEPENDS_ON`/`CAUSED_BY`/
    /// `RELATES_TO` edges. `Symbol`/`File` nodes are cleared separately by the
    /// per-file `delete_symbols_in_file` / `delete_file_node` path. Idempotent:
    /// a no-op for repos with no services/contracts.
    pub fn clear_repo_derived_nodes(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::clear_repo_derived_nodes_on(&conn, repo_uid)
    }

    /// Like [`clear_repo_derived_nodes`](Self::clear_repo_derived_nodes) but
    /// operates on an existing connection/transaction.
    pub fn clear_repo_derived_nodes_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        Self::clear_repo_services_on(conn, repo_uid)?;
        // Contract nodes for this repo (table may not exist on older DBs).
        if let Err(e) = exec_params(
            conn,
            "MATCH (c:Contract {repo_uid: $uid}) DETACH DELETE c",
            vec![("uid", lbug::Value::String(repo_uid.to_string()))],
        ) {
            tracing::trace!("clear_repo_derived_nodes: Contract delete skipped: {e}");
        }
        Ok(())
    }

    /// Clear services before inserting their replacement in the same transaction.
    pub fn clear_repo_services_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (s:Service {repo_uid: $uid}) DETACH DELETE s",
            vec![("uid", lbug::Value::String(repo_uid.to_string()))],
        )
    }

    /// Existing service identities needed to publish a repository delta.
    pub fn repo_service_uids(
        &self,
        repo_uid: &str,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("MATCH (svc:Service {repo_uid: $repo}) RETURN svc.uid")
            .map_err(|e| StoreError::Query(format!("prepare repo service IDs: {e}")))?;
        let rows = conn
            .execute(&mut stmt, vec![("repo", repo_uid.into())])
            .map_err(|e| StoreError::Query(format!("read repo service IDs: {e}")))?;
        rows.map(|row| crate::read::extract_string(&row, 0))
            .collect()
    }

    /// Retire a touched service only after its last symbol edge disappears.
    /// Unaffected services retain their metadata and symbol links.
    pub fn delete_empty_repo_services_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        service_uids: &[&str],
    ) -> Result<(), StoreError> {
        if service_uids.is_empty() {
            return Ok(());
        }
        let live: std::collections::HashSet<_> = {
            let mut stmt = conn
                .prepare(
                    "MATCH (svc:Service)-[:SERVICE_HAS_SYMBOL]->(:Symbol) \
                 WHERE svc.repo_uid = $repo AND svc.uid IN $uids RETURN DISTINCT svc.uid",
                )
                .map_err(|e| StoreError::Query(format!("prepare live service IDs: {e}")))?;
            let rows = conn
                .execute(
                    &mut stmt,
                    vec![
                        ("repo", repo_uid.into()),
                        ("uids", string_list(service_uids)),
                    ],
                )
                .map_err(|e| StoreError::Query(format!("read live service IDs: {e}")))?;
            rows.map(|row| crate::read::extract_string(&row, 0))
                .collect::<Result<_, _>>()?
        };
        let empty: Vec<_> = service_uids
            .iter()
            .copied()
            .filter(|uid| !live.contains(*uid))
            .collect();
        if empty.is_empty() {
            return Ok(());
        }
        exec_params(
            conn,
            "MATCH (svc:Service) WHERE svc.repo_uid = $repo AND svc.uid IN $uids DETACH DELETE svc",
            vec![("repo", repo_uid.into()), ("uids", string_list(&empty))],
        )
    }

    /// Cascade-delete every graph row whose `instance_id` matches `id`:
    /// all Repos (with their files, symbols, services, contracts), all
    /// Vaults (with their notes/headings/sections via
    /// `delete_vault_cascade`), and all Projects. Composes the same
    /// per-Repo cleanup that `index --force` uses, so no novel write
    /// paths are introduced. Idempotent: returns zero counts on a clean
    /// DB. Useful for recovering from a misconfigured `instance merge`
    /// that left an orphan instance ID behind.
    pub fn purge_instance(&self, id: &str) -> Result<PurgeInstanceResult, StoreError> {
        Self::legacy_mutation_result(self.purge_instance_with_outcome(id))
    }

    /// Purge one instance while retaining every confirmed count if a later
    /// stage fails. Discovery, including exact orphan UIDs, completes before
    /// the first destructive statement.
    pub fn purge_instance_with_outcome(
        &self,
        id: &str,
    ) -> Result<MutationOutcome<PurgeInstanceResult>, StoreError> {
        self.purge_instance_with_outcome_inner(id, PurgeInstanceFaults::default())
    }

    #[cfg(test)]
    fn purge_instance_with_outcome_and_faults(
        &self,
        id: &str,
        faults: PurgeInstanceFaults,
    ) -> Result<MutationOutcome<PurgeInstanceResult>, StoreError> {
        self.purge_instance_with_outcome_inner(id, faults)
    }

    fn purge_instance_with_outcome_inner(
        &self,
        id: &str,
        faults: PurgeInstanceFaults,
    ) -> Result<MutationOutcome<PurgeInstanceResult>, StoreError> {
        let plan = self.plan_purge_instance(id)?;
        let planned_orphans = plan
            .orphan_targets
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut result = PurgeInstanceResult {
            code_repo_uids: plan.code_repo_uids,
            ..PurgeInstanceResult::default()
        };
        let mut confirmed_changed = false;
        let mut mutation_warnings = Vec::new();

        for (index, repo) in plan.repos.iter().enumerate() {
            if faults.before_repo == Some(index) {
                return Self::purge_stage_error(
                    result,
                    confirmed_changed,
                    mutation_warnings,
                    "purge-repo",
                    StoreError::Query(format!("injected failure before purge Repo {}", repo.uid)),
                );
            }
            let child = match self.delete_repo_cascade_with_outcome(&repo.uid) {
                Ok(child) => child,
                Err(error) => {
                    return Self::purge_stage_error(
                        result,
                        confirmed_changed,
                        mutation_warnings,
                        "purge-repo",
                        error,
                    );
                }
            };
            mutation_warnings.extend(child.mutation_warnings);
            if child.confirmed_changed {
                confirmed_changed = true;
                result.files += child.value.files_deleted;
                result.symbols += child.value.symbols_deleted;
            }
            match child.disposition {
                MutationDisposition::ConfirmedNoChange => {}
                MutationDisposition::CommittedComplete => result.repos += 1,
                MutationDisposition::CommittedPartial | MutationDisposition::Ambiguous => {
                    return Ok(MutationOutcome {
                        disposition: child.disposition,
                        confirmed_changed,
                        value: result,
                        primary_failure: child.primary_failure,
                        mutation_warnings,
                    });
                }
            }
        }

        for (index, vault) in plan.vaults.iter().enumerate() {
            if faults.before_vault == Some(index) {
                return Self::purge_stage_error(
                    result,
                    confirmed_changed,
                    mutation_warnings,
                    "purge-vault",
                    StoreError::Query(format!("injected failure before purge Vault {}", vault.uid)),
                );
            }
            let child = match self.delete_vault_cascade_with_classified_outcome(&vault.uid) {
                Ok(child) => child,
                Err(error) => {
                    return Self::purge_stage_error(
                        result,
                        confirmed_changed,
                        mutation_warnings,
                        "purge-vault",
                        error,
                    );
                }
            };
            mutation_warnings.extend(child.mutation_warnings);
            if child.confirmed_changed {
                confirmed_changed = true;
                result.notes += child.value.notes_deleted;
            }
            match child.disposition {
                MutationDisposition::ConfirmedNoChange => {}
                MutationDisposition::CommittedComplete => result.vaults += 1,
                MutationDisposition::CommittedPartial | MutationDisposition::Ambiguous => {
                    return Ok(MutationOutcome {
                        disposition: child.disposition,
                        confirmed_changed,
                        value: result,
                        primary_failure: child.primary_failure,
                        mutation_warnings,
                    });
                }
            }
        }

        for project in &plan.projects {
            let child = match self.delete_project_cascade_classified(&project.uid) {
                Ok(child) => child,
                Err(error) => {
                    return Self::purge_stage_error(
                        result,
                        confirmed_changed,
                        mutation_warnings,
                        "purge-project",
                        error,
                    );
                }
            };
            mutation_warnings.extend(child.mutation_warnings);
            if child.confirmed_changed {
                confirmed_changed = true;
            }
            match child.disposition {
                MutationDisposition::ConfirmedNoChange => {}
                MutationDisposition::CommittedComplete => result.projects += 1,
                MutationDisposition::CommittedPartial | MutationDisposition::Ambiguous => {
                    return Ok(MutationOutcome {
                        disposition: child.disposition,
                        confirmed_changed,
                        value: result,
                        primary_failure: child.primary_failure,
                        mutation_warnings,
                    });
                }
            }
        }

        for (index, target) in plan.orphan_targets.iter().enumerate() {
            let child = match self.delete_exact_purge_orphan(
                target,
                faults.orphan_commit_after == Some(index),
                faults.orphan_probe,
            ) {
                Ok(child) => child,
                Err(error) => {
                    return Self::purge_stage_error(
                        result,
                        confirmed_changed,
                        mutation_warnings,
                        "purge-orphan",
                        error,
                    );
                }
            };
            mutation_warnings.extend(child.mutation_warnings);
            if child.confirmed_changed {
                confirmed_changed = true;
                result.orphans_swept += child.value;
                if target.code {
                    result.code_orphans_swept += child.value;
                }
            }
            match child.disposition {
                MutationDisposition::ConfirmedNoChange | MutationDisposition::CommittedComplete => {
                }
                MutationDisposition::CommittedPartial | MutationDisposition::Ambiguous => {
                    return Ok(MutationOutcome {
                        disposition: child.disposition,
                        confirmed_changed,
                        value: result,
                        primary_failure: child.primary_failure,
                        mutation_warnings,
                    });
                }
            }
        }

        let final_orphans = match self.list_exact_purge_orphans(id) {
            Ok(targets) => targets
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            Err(error) => {
                return Ok(MutationOutcome {
                    disposition: MutationDisposition::Ambiguous,
                    confirmed_changed,
                    value: result,
                    primary_failure: Some(MutationFailure::new(
                        "purge-final-probe",
                        format!("exact purge final probe failed: {error}"),
                    )),
                    mutation_warnings,
                });
            }
        };
        if !final_orphans.is_subset(&planned_orphans) || !final_orphans.is_empty() {
            return Ok(MutationOutcome {
                disposition: MutationDisposition::Ambiguous,
                confirmed_changed,
                value: result,
                primary_failure: Some(MutationFailure::new(
                    "purge-final-probe",
                    "exact purge final probe observed remaining or unexpected targets",
                )),
                mutation_warnings,
            });
        }

        Ok(MutationOutcome {
            disposition: if confirmed_changed {
                MutationDisposition::CommittedComplete
            } else {
                MutationDisposition::ConfirmedNoChange
            },
            confirmed_changed,
            value: result,
            primary_failure: None,
            mutation_warnings,
        })
    }

    fn purge_stage_error(
        value: PurgeInstanceResult,
        confirmed_changed: bool,
        mutation_warnings: Vec<MutationFailure>,
        stage: &'static str,
        error: StoreError,
    ) -> Result<MutationOutcome<PurgeInstanceResult>, StoreError> {
        if !confirmed_changed {
            return Err(error);
        }
        Ok(MutationOutcome {
            disposition: MutationDisposition::CommittedPartial,
            confirmed_changed: true,
            value,
            primary_failure: Some(MutationFailure::new(stage, error)),
            mutation_warnings,
        })
    }

    fn plan_purge_instance(&self, id: &str) -> Result<PurgeInstancePlan, StoreError> {
        let code_repo_uids = self.list_purge_code_repo_uids(id)?;
        let mut repos = self.list_repos(Some(id))?;
        let mut vaults = self.list_vaults(Some(id))?;
        let mut projects = self
            .list_projects()?
            .into_iter()
            .filter(|project| project.instance_id == id)
            .collect::<Vec<_>>();
        let orphan_targets = self.list_exact_purge_orphans(id)?;
        repos.sort_by(|left, right| left.uid.cmp(&right.uid));
        vaults.sort_by(|left, right| left.uid.cmp(&right.uid));
        projects.sort_by(|left, right| left.uid.cmp(&right.uid));
        Ok(PurgeInstancePlan {
            repos,
            vaults,
            projects,
            orphan_targets,
            code_repo_uids,
        })
    }

    fn list_exact_purge_orphans(&self, id: &str) -> Result<Vec<PurgeOrphanTarget>, StoreError> {
        let conn = self.conn()?;
        let mut targets = Vec::new();
        for (label, prefix, code) in [
            ("Symbol", format!("sym:repo:{id}:"), true),
            ("File", format!("file:repo:{id}:"), true),
            ("Service", format!("svc:repo:{id}:"), true),
            ("Note", format!("note:vlt:{id}:"), false),
            ("Heading", format!("head:note:vlt:{id}:"), false),
            ("Section", format!("sec:note:vlt:{id}:"), false),
            ("Tag", format!("tag:vlt:{id}:"), false),
            ("Repo", format!("repo:{id}:"), true),
            ("Vault", format!("vlt:{id}:"), false),
            ("Project", format!("proj:{id}:"), false),
        ] {
            let query = format!("MATCH (n:{label}) WHERE n.uid STARTS WITH $p RETURN n.uid");
            let mut statement = conn.prepare(&query).map_err(|error| {
                StoreError::Query(format!("prepare exact purge {label} plan: {error}"))
            })?;
            let rows = conn
                .execute(&mut statement, vec![("p", lbug::Value::String(prefix))])
                .map_err(|error| {
                    StoreError::Query(format!("execute exact purge {label} plan: {error}"))
                })?;
            for row in rows {
                let Some(lbug::Value::String(uid)) = row.first() else {
                    return Err(StoreError::Query(format!(
                        "malformed exact purge {label} identity: {:?}",
                        row.first()
                    )));
                };
                targets.push(PurgeOrphanTarget {
                    label,
                    uid: uid.clone(),
                    code,
                });
            }
        }

        let repo_prefix = format!("repo:{id}:");
        if let Ok(mut statement) =
            conn.prepare("MATCH (n:Contract) WHERE n.repo_uid STARTS WITH $p RETURN n.uid")
        {
            let rows = conn
                .execute(
                    &mut statement,
                    vec![("p", lbug::Value::String(repo_prefix))],
                )
                .map_err(|error| {
                    StoreError::Query(format!("execute exact purge Contract plan: {error}"))
                })?;
            for row in rows {
                let Some(lbug::Value::String(uid)) = row.first() else {
                    return Err(StoreError::Query(format!(
                        "malformed exact purge Contract identity: {:?}",
                        row.first()
                    )));
                };
                targets.push(PurgeOrphanTarget {
                    label: "Contract",
                    uid: uid.clone(),
                    code: true,
                });
            }
        }
        targets.sort();
        let original_len = targets.len();
        targets.dedup();
        if targets.len() != original_len {
            return Err(StoreError::Query(
                "duplicate identity in exact purge plan".to_string(),
            ));
        }
        Ok(targets)
    }

    fn delete_exact_purge_orphan(
        &self,
        target: &PurgeOrphanTarget,
        commit_after: bool,
        probe_fault: bool,
    ) -> Result<MutationOutcome<usize>, StoreError> {
        if !self.purge_orphan_target_exists(target, false)? {
            return Ok(MutationOutcome {
                disposition: MutationDisposition::ConfirmedNoChange,
                confirmed_changed: false,
                value: 0,
                primary_failure: None,
                mutation_warnings: Vec::new(),
            });
        }

        let transaction = self.begin_transaction()?;
        let query = format!("MATCH (n:{} {{uid: $uid}}) DETACH DELETE n", target.label);
        if let Err(primary) = exec_params(
            &transaction,
            &query,
            vec![("uid", lbug::Value::String(target.uid.clone()))],
        ) {
            return match self.rollback_transaction(&transaction) {
                Ok(()) => Err(primary),
                Err(rollback) => self.classify_exact_purge_orphan_error(
                    target,
                    primary,
                    Some(rollback),
                    probe_fault,
                ),
            };
        }

        let commit = self.commit_transaction(&transaction).and_then(|()| {
            if commit_after {
                Err(StoreError::Query(format!(
                    "injected commit acknowledgement failure for purge {} {}",
                    target.label, target.uid
                )))
            } else {
                Ok(())
            }
        });
        match commit {
            Ok(()) => Ok(MutationOutcome {
                disposition: MutationDisposition::CommittedComplete,
                confirmed_changed: true,
                value: 1,
                primary_failure: None,
                mutation_warnings: Vec::new(),
            }),
            Err(primary) => {
                self.classify_exact_purge_orphan_error(target, primary, None, probe_fault)
            }
        }
    }

    fn classify_exact_purge_orphan_error(
        &self,
        target: &PurgeOrphanTarget,
        primary: StoreError,
        rollback: Option<StoreError>,
        probe_fault: bool,
    ) -> Result<MutationOutcome<usize>, StoreError> {
        match self.purge_orphan_target_exists(target, probe_fault) {
            Ok(true) if rollback.is_none() => Err(primary),
            Ok(true) => Ok(MutationOutcome {
                disposition: MutationDisposition::Ambiguous,
                confirmed_changed: false,
                value: 0,
                primary_failure: Some(MutationFailure::new(
                    "purge-orphan",
                    format!(
                        "{primary}; rollback failed: {}",
                        rollback.expect("checked above")
                    ),
                )),
                mutation_warnings: Vec::new(),
            }),
            Ok(false) => Ok(MutationOutcome {
                disposition: MutationDisposition::CommittedComplete,
                confirmed_changed: true,
                value: 1,
                primary_failure: None,
                mutation_warnings: vec![MutationFailure::new("purge-orphan", primary)],
            }),
            Err(probe) => Ok(MutationOutcome {
                disposition: MutationDisposition::Ambiguous,
                confirmed_changed: false,
                value: 0,
                primary_failure: Some(MutationFailure::new(
                    "purge-orphan",
                    format!(
                        "{primary}; exact orphan liveness probe failed: {probe}{}",
                        rollback
                            .map(|error| format!("; rollback failed: {error}"))
                            .unwrap_or_default()
                    ),
                )),
                mutation_warnings: Vec::new(),
            }),
        }
    }

    fn purge_orphan_target_exists(
        &self,
        target: &PurgeOrphanTarget,
        fault: bool,
    ) -> Result<bool, StoreError> {
        if fault {
            return Err(StoreError::Query(
                "injected exact purge orphan probe failure".to_string(),
            ));
        }
        self.instance_merge_node_exists(target.label, &target.uid)
    }

    /// Return every repo UID whose registry row or code children would be
    /// affected by [`purge_instance`](Self::purge_instance). Daemon callers
    /// use this before the non-transactional purge so sidecars can still be
    /// reconciled if a later deletion returns an error.
    pub fn list_purge_code_repo_uids(&self, id: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let prefix = format!("repo:{id}:");
        let mut uids = std::collections::HashSet::new();

        for label in ["Symbol", "File", "Service", "Contract"] {
            let query = format!(
                "MATCH (n:{label}) WHERE n.repo_uid STARTS WITH $p RETURN DISTINCT n.repo_uid"
            );
            let Ok(mut stmt) = conn.prepare(&query) else {
                // Optional/legacy tables (notably Contract) may not exist.
                continue;
            };
            let rows = conn
                .execute(&mut stmt, vec![("p", lbug::Value::String(prefix.clone()))])
                .map_err(|e| StoreError::Query(format!("list {label} purge repos: {e}")))?;
            for row in rows {
                if let Some(lbug::Value::String(uid)) = row.first() {
                    uids.insert(uid.clone());
                }
            }
        }

        let mut stmt = conn
            .prepare("MATCH (r:Repo) WHERE r.uid STARTS WITH $p RETURN r.uid")
            .map_err(|e| StoreError::Query(format!("prepare purge repo UIDs: {e}")))?;
        let rows = conn
            .execute(&mut stmt, vec![("p", lbug::Value::String(prefix))])
            .map_err(|e| StoreError::Query(format!("list purge repo UIDs: {e}")))?;
        for row in rows {
            if let Some(lbug::Value::String(uid)) = row.first() {
                uids.insert(uid.clone());
            }
        }

        let mut uids = uids.into_iter().collect::<Vec<_>>();
        uids.sort();
        Ok(uids)
    }

    /// Insert a single CROSS_REPO_LINK edge between two Symbol nodes.
    pub fn insert_cross_repo_link(
        &self,
        from_uid: &str,
        to_uid: &str,
        confidence: f32,
        link_type: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (a:Symbol {uid: $from}), (b:Symbol {uid: $to}) \
             CREATE (a)-[:CROSS_REPO_LINK {confidence: $conf, link_type: $lt}]->(b)",
            vec![
                ("from", lbug::Value::String(from_uid.to_string())),
                ("to", lbug::Value::String(to_uid.to_string())),
                ("conf", lbug::Value::Double(confidence as f64)),
                ("lt", lbug::Value::String(link_type.to_string())),
            ],
        )
    }

    /// Restore incremental memberships without COPY's forced checkpoint.
    /// Watchers commit one complete note per writer lease, so even a one-row
    /// COPY would otherwise checkpoint the whole graph for every changed file.
    /// Bulk materialization keeps its COPY path. Missing endpoints must still
    /// fail, rather than silently dropping an expected membership via MATCH.
    fn restore_incremental_project_note_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        if edges.is_empty() {
            return Ok(());
        }
        let mut statement = conn
            .prepare(
                "MATCH (p:Project {uid: $pid}), (n:Note {uid: $nid}) \
                 CREATE (p)-[r:PROJECT_INCLUDES_NOTE {confidence: 1.0}]->(n) RETURN count(r)",
            )
            .map_err(|e| StoreError::Query(format!("prepare project membership: {e}")))?;
        for (project_uid, note_uid) in edges {
            let mut rows = conn
                .execute(
                    &mut statement,
                    vec![
                        ("pid", lbug::Value::String((*project_uid).to_string())),
                        ("nid", lbug::Value::String((*note_uid).to_string())),
                    ],
                )
                .map_err(|e| StoreError::Query(format!("restore project membership: {e}")))?;
            if !matches!(rows.next().as_deref(), Some([lbug::Value::Int64(1)])) {
                return Err(StoreError::Query(format!(
                    "missing endpoint restoring project membership {project_uid} -> {note_uid}"
                )));
            }
        }
        Ok(())
    }

    pub fn batch_insert_project_note_edges(
        &self,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::batch_insert_project_note_edges_on(&conn, edges)
    }

    /// Insert materialized project-note membership using an existing
    /// transaction connection.
    pub fn batch_insert_project_note_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        edges: &[(&str, &str)],
    ) -> Result<(), StoreError> {
        let owned = edges
            .iter()
            .map(|(from, to)| ((*from).to_string(), (*to).to_string()))
            .collect::<Vec<_>>();
        Self::copy_project_edges_on(conn, "PROJECT_INCLUDES_NOTE", &owned, 1.0)
    }

    pub fn batch_insert_project_symbol_edges(
        &self,
        project_uid: &str,
        symbol_uids: &[String],
        confidence: f32,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let edges = symbol_uids
            .iter()
            .map(|symbol_uid| (project_uid.to_string(), symbol_uid.clone()))
            .collect::<Vec<_>>();
        Self::copy_project_edges_on(&conn, "PROJECT_INCLUDES_SYMBOL", &edges, confidence)
    }

    fn copy_project_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        relationship: &'static str,
        edges: &[(String, String)],
        confidence: f32,
    ) -> Result<(), StoreError> {
        if edges.is_empty() {
            return Ok(());
        }
        let copy_started = std::time::Instant::now();
        let tmp_dir =
            tempfile::tempdir().map_err(|e| StoreError::Query(format!("tempdir: {e}")))?;
        let csv_path = tmp_dir.path().join(format!("{relationship}.csv"));
        write_project_edge_csv(edges, confidence, &csv_path)?;
        let csv_str = csv_path.display().to_string().replace('\\', "/");
        conn.query(&format!(
            "COPY {relationship} FROM '{csv_str}' {COPY_CSV_OPTS}"
        ))
        .map_err(|e| StoreError::Query(format!("COPY {relationship}: {e}")))?;
        tracing::info!(target: "nestweaver_store::materialization_timing",
            phase = "copy", relationship, rows = edges.len(),
            elapsed_ms = copy_started.elapsed().as_secs_f64() * 1000.0,
            "project materialization phase");
        Ok(())
    }

    /// Use transactional CREATE for the small Project-to-Project topology.
    /// LadybugDB 0.19.1 can leave an unreadable component adjacency chunk when
    /// a later parent COPY aborts after a component COPY (including self edges).
    /// Keep bulk COPY for the high-volume Note/Symbol memberships, but avoid
    /// that unsafe native COPY rollback combination for topology relationships.
    fn insert_project_topology_edges_on(
        conn: &crate::db::StoreConnection<'_>,
        relationship: &'static str,
        edges: &[(String, String)],
    ) -> Result<(), StoreError> {
        if edges.is_empty() {
            return Ok(());
        }
        let mut statement = conn
            .prepare(&format!(
                "MATCH (source:Project {{uid: $source}}), (target:Project {{uid: $target}}) \
                 CREATE (source)-[:{relationship} {{confidence: 1.0}}]->(target) RETURN source.uid"
            ))
            .map_err(|error| StoreError::Query(format!("prepare {relationship}: {error}")))?;
        for (source, target) in edges {
            let mut rows = conn
                .execute(
                    &mut statement,
                    vec![
                        ("source", lbug::Value::String(source.clone())),
                        ("target", lbug::Value::String(target.clone())),
                    ],
                )
                .map_err(|error| StoreError::Query(format!("insert {relationship}: {error}")))?;
            // MATCH without an endpoint succeeds with zero rows. Reject that
            // explicitly so incomplete topology can never be committed.
            if rows.next().is_none() {
                return Err(StoreError::Query(format!(
                    "insert {relationship}: missing endpoint for {source} -> {target}"
                )));
            }
        }
        Ok(())
    }

    /// Atomically replace all explicitly configured Project nodes and their
    /// membership relationships. Planning is deliberately performed by the
    /// engine before this call, so a lookup or remote-source failure cannot
    /// erase the previously published project graph.
    pub fn replace_materialized_projects(
        &self,
        projects: &[Project],
        note_edges: &[(String, String)],
        symbol_edges: &[(String, String)],
        component_edges: &[(String, String)],
        parent_edges: &[(String, String)],
    ) -> Result<ReplaceMaterializedProjectsOutcome, ReplaceMaterializedProjectsError> {
        let target_uids = projects
            .iter()
            .map(|project| project.uid.as_str())
            .collect::<std::collections::HashSet<_>>();
        for (relationship, edges) in [
            ("PROJECT_INCLUDES_NOTE", note_edges),
            ("PROJECT_INCLUDES_SYMBOL", symbol_edges),
        ] {
            if let Some((source, _)) = edges
                .iter()
                .find(|(source, _)| !target_uids.contains(source.as_str()))
            {
                return Err(StoreError::Query(format!(
                    "{relationship} source Project {source} is not configured"
                ))
                .into());
            }
        }
        for (relationship, edges) in [
            ("PROJECT_HAS_COMPONENT", component_edges),
            ("PROJECT_HAS_PARENT", parent_edges),
        ] {
            if let Some((source, _)) = edges
                .iter()
                .find(|(source, _)| !target_uids.contains(source.as_str()))
            {
                return Err(StoreError::Query(format!(
                    "{relationship} source Project {source} is not configured"
                ))
                .into());
            }
            if let Some((_, target)) = edges
                .iter()
                .find(|(_, target)| !target_uids.contains(target.as_str()))
            {
                return Err(StoreError::Query(format!(
                    "{relationship} target Project {target} is not configured"
                ))
                .into());
            }
        }

        let existing = self.list_projects()?;
        let target_names = projects
            .iter()
            .map(|project| project.name.to_lowercase())
            .collect::<std::collections::HashSet<_>>();
        let stale_uids = existing
            .iter()
            .filter(|project| {
                target_names.contains(&project.name.to_lowercase())
                    && !target_uids.contains(project.uid.as_str())
            })
            .map(|project| project.uid.clone())
            .collect::<Vec<_>>();

        self.replace_materialized_projects_transaction(
            projects,
            note_edges,
            symbol_edges,
            component_edges,
            parent_edges,
            &stale_uids,
            true,
        )
    }

    /// Which configured project-note memberships are still absent. A caller
    /// can use this read-only probe to avoid taking a write lease on a no-op.
    pub fn missing_project_note_memberships(
        &self,
        desired: &[(String, String)],
    ) -> Result<Vec<(String, String)>, StoreError> {
        let existing = self.list_project_edge_pairs("PROJECT_INCLUDES_NOTE")?;
        Ok(desired
            .iter()
            .filter(|pair| !existing.contains(*pair))
            .cloned()
            .collect())
    }

    /// Add only missing memberships in one transaction. Returns the number
    /// added, so a reconciler can publish only when the graph changed.
    pub fn add_project_note_memberships(
        &self,
        desired: &[(String, String)],
    ) -> Result<usize, StoreError> {
        let missing = self.missing_project_note_memberships(desired)?;
        if missing.is_empty() {
            return Ok(0);
        }
        let conn = self.begin_transaction()?;
        match Self::copy_project_edges_on(&conn, "PROJECT_INCLUDES_NOTE", &missing, 1.0) {
            Ok(()) => {
                self.commit_transaction(&conn)?;
                Ok(missing.len())
            }
            Err(error) => {
                let _ = self.rollback_transaction(&conn);
                Err(error)
            }
        }
    }

    /// Atomically reconcile Projects discovered from vault folders and only
    /// their note memberships.
    ///
    /// Implicit detection is not authoritative for configured repository,
    /// component, or parent topology. Feeding empty arrays for those
    /// relationship kinds to [`Self::replace_materialized_projects`] would
    /// therefore erase valid configured edges. This narrow entry point carries
    /// the incumbent non-note relationships into the replacement transaction
    /// unchanged while retaining its rollback/recovery guarantees.
    pub fn replace_implicit_project_note_memberships(
        &self,
        projects: &[Project],
        note_edges: &[(String, String)],
    ) -> Result<ReplaceMaterializedProjectsOutcome, ReplaceMaterializedProjectsError> {
        let target_uids = projects
            .iter()
            .map(|project| project.uid.as_str())
            .collect::<std::collections::HashSet<_>>();
        if let Some((source, _)) = note_edges
            .iter()
            .find(|(source, _)| !target_uids.contains(source.as_str()))
        {
            return Err(StoreError::Query(format!(
                "PROJECT_INCLUDES_NOTE source Project {source} was not implicitly detected"
            ))
            .into());
        }

        let existing = self.list_projects()?;
        // Folder detection only knows the synthetic identity it would use for
        // a new implicit Project. When that UID is already configured, its
        // authored metadata remains authoritative; implicit detection owns
        // only the Project's note membership.
        let reconciled_projects = projects
            .iter()
            .map(|detected| {
                existing
                    .iter()
                    .find(|project| project.uid == detected.uid)
                    .cloned()
                    .unwrap_or_else(|| detected.clone())
            })
            .collect::<Vec<_>>();
        let target_names = projects
            .iter()
            .map(|project| project.name.to_lowercase())
            .collect::<std::collections::HashSet<_>>();
        let stale_uids = existing
            .iter()
            .filter(|project| {
                target_names.contains(&project.name.to_lowercase())
                    && !target_uids.contains(project.uid.as_str())
            })
            .map(|project| project.uid.clone())
            .collect::<Vec<_>>();

        // Passing the complete incumbent sets makes them desired state for
        // this transaction, so only PROJECT_INCLUDES_NOTE is reconciled for
        // the detected Projects.
        let symbol_edges = self
            .list_project_edge_pairs("PROJECT_INCLUDES_SYMBOL")?
            .into_iter()
            .collect::<Vec<_>>();
        let component_edges = self
            .list_project_edge_pairs("PROJECT_HAS_COMPONENT")?
            .into_iter()
            .collect::<Vec<_>>();
        let parent_edges = self
            .list_project_edge_pairs("PROJECT_HAS_PARENT")?
            .into_iter()
            .collect::<Vec<_>>();

        self.replace_materialized_projects_transaction(
            &reconciled_projects,
            note_edges,
            &symbol_edges,
            &component_edges,
            &parent_edges,
            &stale_uids,
            true,
        )
    }

    /// Replace one externally-fetched wiki Note and its complete structural
    /// topology in a single transaction, then attach it to its Project.
    ///
    /// The old materializer performed Note, Heading, Section, and edge writes
    /// independently and ignored several failures. A successful return could
    /// consequently describe a partially-published document. This operation
    /// either leaves an already-identical topology untouched or publishes the
    /// complete replacement atomically.
    pub fn replace_project_wiki_note(
        &self,
        project_uid: &str,
        note: &Note,
        headings: &[Heading],
        sections: &[Section],
    ) -> Result<ReplaceMaterializedProjectsOutcome, StoreError> {
        self.replace_project_wiki_note_memberships(
            &[project_uid.to_string()],
            note,
            headings,
            sections,
        )
    }

    /// Replace one externally-fetched wiki Note and attach its complete set of
    /// configured Project memberships in the same transaction.
    pub fn replace_project_wiki_note_memberships(
        &self,
        project_uids: &[String],
        note: &Note,
        headings: &[Heading],
        sections: &[Section],
    ) -> Result<ReplaceMaterializedProjectsOutcome, StoreError> {
        let desired_project_uid_refs = unique_uid_set(
            "wiki Project membership",
            project_uids.iter().map(String::as_str),
        )?;
        if desired_project_uid_refs.is_empty() {
            return Err(StoreError::Query(format!(
                "wiki Note {} has no configured Project membership",
                note.uid
            )));
        }
        let desired_project_uids = desired_project_uid_refs
            .into_iter()
            .map(str::to_string)
            .collect::<std::collections::HashSet<_>>();
        let existing_project_uids = self
            .list_projects()?
            .into_iter()
            .map(|project| project.uid)
            .collect::<std::collections::HashSet<_>>();
        if let Some(project_uid) = desired_project_uids
            .iter()
            .find(|project_uid| !existing_project_uids.contains(*project_uid))
        {
            return Err(StoreError::Query(format!(
                "wiki Note {} references missing Project {project_uid}",
                note.uid
            )));
        }
        let heading_uids = unique_uid_set(
            "wiki Heading",
            headings.iter().map(|heading| heading.uid.as_str()),
        )?;
        let _section_uids = unique_uid_set(
            "wiki Section",
            sections.iter().map(|section| section.uid.as_str()),
        )?;
        for heading in headings {
            if heading.note_uid != note.uid {
                return Err(StoreError::Query(format!(
                    "wiki Heading {} belongs to {}, expected {}",
                    heading.uid, heading.note_uid, note.uid
                )));
            }
        }
        for section in sections {
            if section.note_uid != note.uid
                || section
                    .heading_uid
                    .as_deref()
                    .is_some_and(|uid| !heading_uids.contains(uid))
            {
                return Err(StoreError::Query(format!(
                    "wiki Section {} references an endpoint outside Note {} replacement input",
                    section.uid, note.uid
                )));
            }
        }

        if self.project_wiki_note_matches(&desired_project_uids, note, headings, sections)? {
            return Ok(ReplaceMaterializedProjectsOutcome {
                disposition: ProjectMutationDisposition::ConfirmedUnchanged,
            });
        }

        let note_heading_edges = headings
            .iter()
            .map(|heading| (note.uid.as_str(), heading.uid.as_str()))
            .collect::<Vec<_>>();
        let note_section_edges = sections
            .iter()
            .map(|section| (note.uid.as_str(), section.uid.as_str()))
            .collect::<Vec<_>>();
        let heading_section_edges = sections
            .iter()
            .filter_map(|section| {
                section
                    .heading_uid
                    .as_deref()
                    .map(|heading_uid| (heading_uid, section.uid.as_str()))
            })
            .collect::<Vec<_>>();
        let project_note_edges = project_uids
            .iter()
            .map(|project_uid| (project_uid.as_str(), note.uid.as_str()))
            .collect::<Vec<_>>();

        let conn = self.begin_transaction()?;
        let mutation = (|| {
            Self::delete_note_cascade_on(&conn, &note.uid)?;
            Self::batch_insert_notes_on(&conn, std::slice::from_ref(note))?;
            Self::batch_insert_headings_on(&conn, headings)?;
            Self::batch_insert_sections_on(&conn, sections)?;
            Self::batch_insert_note_heading_edges_on(&conn, &note_heading_edges)?;
            Self::batch_insert_note_section_edges_on(&conn, &note_section_edges)?;
            Self::batch_insert_heading_section_edges_on(&conn, &heading_section_edges)?;
            Self::batch_insert_project_note_edges_on(&conn, &project_note_edges)?;
            Self::mark_regex_scope_dirty_on(&conn, &note.vault_uid, false)?;
            Ok(())
        })();
        if let Err(error) = mutation {
            return match self.rollback_transaction(&conn) {
                Ok(()) => Err(error),
                Err(rollback) => Err(StoreError::Query(format!(
                    "{error}; atomic wiki Note replacement rollback failed: {rollback}"
                ))),
            };
        }
        if let Err(error) = self.commit_transaction(&conn) {
            return Err(StoreError::Query(format!(
                "atomic wiki Note replacement commit failed: {error}"
            )));
        }
        Ok(ReplaceMaterializedProjectsOutcome {
            disposition: ProjectMutationDisposition::Changed,
        })
    }

    fn project_wiki_note_matches(
        &self,
        desired_project_uids: &std::collections::HashSet<String>,
        desired_note: &Note,
        desired_headings: &[Heading],
        desired_sections: &[Section],
    ) -> Result<bool, StoreError> {
        let existing_note = match self.lookup_note(&desired_note.uid) {
            Ok(note) => note,
            Err(StoreError::NotFound) => return Ok(false),
            Err(error) => return Err(error),
        };
        if !same_materialized_note(&existing_note, desired_note) {
            return Ok(false);
        }

        let mut existing_headings = self
            .list_all_headings()?
            .into_iter()
            .filter(|heading| heading.note_uid == desired_note.uid)
            .collect::<Vec<_>>();
        let mut desired_headings = desired_headings.iter().collect::<Vec<_>>();
        existing_headings.sort_by(|left, right| left.uid.cmp(&right.uid));
        desired_headings.sort_by(|left, right| left.uid.cmp(&right.uid));
        if existing_headings.len() != desired_headings.len()
            || existing_headings
                .iter()
                .zip(&desired_headings)
                .any(|(existing, desired)| !same_materialized_heading(existing, desired))
        {
            return Ok(false);
        }

        let mut existing_sections = self
            .list_all_sections()?
            .into_iter()
            .filter(|section| section.note_uid == desired_note.uid)
            .collect::<Vec<_>>();
        let mut desired_sections = desired_sections.iter().collect::<Vec<_>>();
        existing_sections.sort_by(|left, right| left.uid.cmp(&right.uid));
        desired_sections.sort_by(|left, right| left.uid.cmp(&right.uid));
        if existing_sections.len() != desired_sections.len()
            || existing_sections
                .iter()
                .zip(&desired_sections)
                .any(|(existing, desired)| !same_materialized_section(existing, desired))
        {
            return Ok(false);
        }

        let conn = self.conn()?;
        let actual_project_notes = Self::list_string_targets_on(
            &conn,
            "MATCH (p:Project)-[:PROJECT_INCLUDES_NOTE]->(n:Note {uid: $uid}) RETURN p.uid",
            &desired_note.uid,
            "wiki Project membership",
        )?;
        if &actual_project_notes != desired_project_uids {
            return Ok(false);
        }
        let actual_heading_uids = Self::list_string_targets_on(
            &conn,
            "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_HEADING]->(h:Heading) RETURN h.uid",
            &desired_note.uid,
            "wiki Note headings",
        )?;
        let desired_heading_uids = desired_headings
            .iter()
            .map(|heading| heading.uid.clone())
            .collect::<std::collections::HashSet<_>>();
        if actual_heading_uids != desired_heading_uids {
            return Ok(false);
        }
        let actual_section_uids = Self::list_string_targets_on(
            &conn,
            "MATCH (n:Note {uid: $uid})-[:NOTE_HAS_SECTION]->(s:Section) RETURN s.uid",
            &desired_note.uid,
            "wiki Note sections",
        )?;
        let desired_section_uids = desired_sections
            .iter()
            .map(|section| section.uid.clone())
            .collect::<std::collections::HashSet<_>>();
        if actual_section_uids != desired_section_uids {
            return Ok(false);
        }

        let actual_heading_sections = Self::list_string_pairs_on(
            &conn,
            "MATCH (h:Heading {note_uid: $uid})-[:HEADING_HAS_SECTION]->(s:Section) RETURN h.uid, s.uid",
            &desired_note.uid,
            "wiki heading sections",
        )?;
        let desired_heading_sections = desired_sections
            .iter()
            .filter_map(|section| {
                section
                    .heading_uid
                    .as_ref()
                    .map(|heading_uid| (heading_uid.clone(), section.uid.clone()))
            })
            .collect::<std::collections::HashSet<_>>();
        Ok(actual_heading_sections == desired_heading_sections)
    }

    fn list_string_targets_on(
        conn: &crate::db::StoreConnection<'_>,
        query: &str,
        uid: &str,
        stage: &str,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let mut statement = conn
            .prepare(query)
            .map_err(|error| StoreError::Query(format!("prepare {stage}: {error}")))?;
        let rows = conn
            .execute(
                &mut statement,
                vec![("uid", lbug::Value::String(uid.to_string()))],
            )
            .map_err(|error| StoreError::Query(format!("execute {stage}: {error}")))?;
        rows.map(|row| match row.first() {
            Some(lbug::Value::String(value)) => Ok(value.clone()),
            _ => Err(StoreError::Query(format!("{stage}: malformed target uid"))),
        })
        .collect()
    }

    fn list_string_pairs_on(
        conn: &crate::db::StoreConnection<'_>,
        query: &str,
        uid: &str,
        stage: &str,
    ) -> Result<std::collections::HashSet<(String, String)>, StoreError> {
        let mut statement = conn
            .prepare(query)
            .map_err(|error| StoreError::Query(format!("prepare {stage}: {error}")))?;
        let rows = conn
            .execute(
                &mut statement,
                vec![("uid", lbug::Value::String(uid.to_string()))],
            )
            .map_err(|error| StoreError::Query(format!("execute {stage}: {error}")))?;
        rows.map(|row| match (row.first(), row.get(1)) {
            (Some(lbug::Value::String(source)), Some(lbug::Value::String(target))) => {
                Ok((source.clone(), target.clone()))
            }
            _ => Err(StoreError::Query(format!("{stage}: malformed edge"))),
        })
        .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn replace_materialized_projects_transaction(
        &self,
        projects: &[Project],
        note_edges: &[(String, String)],
        symbol_edges: &[(String, String)],
        component_edges: &[(String, String)],
        parent_edges: &[(String, String)],
        stale_uids: &[String],
        recover_on_failure: bool,
    ) -> Result<ReplaceMaterializedProjectsOutcome, ReplaceMaterializedProjectsError> {
        let planning_started = std::time::Instant::now();
        let existing_note_edges = self.list_project_edge_pairs("PROJECT_INCLUDES_NOTE")?;
        let existing_symbol_edges = self.list_project_edge_pairs("PROJECT_INCLUDES_SYMBOL")?;
        let existing_component_edges = self.list_project_edge_pairs("PROJECT_HAS_COMPONENT")?;
        let existing_parent_edges = self.list_project_edge_pairs("PROJECT_HAS_PARENT")?;
        let desired_note_edges = note_edges
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let desired_symbol_edges = symbol_edges
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let desired_component_edges = component_edges
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let desired_parent_edges = parent_edges
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let affected_sources = projects
            .iter()
            .map(|project| project.uid.as_str())
            .chain(stale_uids.iter().map(String::as_str))
            .collect::<std::collections::HashSet<_>>();
        let stale_targets = stale_uids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        let existing_projects = self.list_projects()?;
        let existing_project_uids = existing_projects
            .iter()
            .map(|project| project.uid.clone())
            .collect::<std::collections::HashSet<_>>();

        let projects_changed = projects.iter().any(|desired| {
            existing_projects
                .iter()
                .find(|existing| existing.uid == desired.uid)
                .is_none_or(|existing| {
                    existing.name != desired.name
                        || existing.summary != desired.summary
                        || existing.instance_id != desired.instance_id
                })
        });

        let note_additions = desired_note_edges
            .difference(&existing_note_edges)
            .cloned()
            .collect::<Vec<_>>();
        let symbol_additions = desired_symbol_edges
            .difference(&existing_symbol_edges)
            .cloned()
            .collect::<Vec<_>>();
        let component_additions = desired_component_edges
            .difference(&existing_component_edges)
            .cloned()
            .collect::<Vec<_>>();
        let parent_additions = desired_parent_edges
            .difference(&existing_parent_edges)
            .cloned()
            .collect::<Vec<_>>();
        let obsolete_note_edges = existing_note_edges
            .iter()
            .filter(|edge| {
                affected_sources.contains(edge.0.as_str()) && !desired_note_edges.contains(*edge)
            })
            .cloned()
            .collect::<Vec<_>>();
        let obsolete_symbol_edges = existing_symbol_edges
            .iter()
            .filter(|edge| {
                affected_sources.contains(edge.0.as_str()) && !desired_symbol_edges.contains(*edge)
            })
            .cloned()
            .collect::<Vec<_>>();
        let obsolete_component_edges = existing_component_edges
            .iter()
            .filter(|edge| {
                (affected_sources.contains(edge.0.as_str())
                    || stale_targets.contains(edge.1.as_str()))
                    && !desired_component_edges.contains(*edge)
            })
            .cloned()
            .collect::<Vec<_>>();
        let obsolete_parent_edges = existing_parent_edges
            .iter()
            .filter(|edge| {
                (affected_sources.contains(edge.0.as_str())
                    || stale_targets.contains(edge.1.as_str()))
                    && !desired_parent_edges.contains(*edge)
            })
            .cloned()
            .collect::<Vec<_>>();

        if !projects_changed
            && stale_uids.is_empty()
            && note_additions.is_empty()
            && symbol_additions.is_empty()
            && component_additions.is_empty()
            && parent_additions.is_empty()
            && obsolete_note_edges.is_empty()
            && obsolete_symbol_edges.is_empty()
            && obsolete_component_edges.is_empty()
            && obsolete_parent_edges.is_empty()
        {
            return Ok(ReplaceMaterializedProjectsOutcome {
                disposition: ProjectMutationDisposition::ConfirmedUnchanged,
            });
        }

        tracing::info!(target: "nestweaver_store::materialization_timing",
            phase = "planning", elapsed_ms = planning_started.elapsed().as_secs_f64() * 1000.0,
            "project materialization phase");
        let conn = self.begin_transaction()?;
        let mutation = (|| {
            for project in projects
                .iter()
                .filter(|project| !existing_project_uids.contains(&project.uid))
            {
                Self::insert_project_on(&conn, project)?;
            }
            // Create every missing edge before deleting any old edge. A COPY
            // endpoint failure therefore rolls back only additive work; it
            // never relies on LadybugDB to resurrect detached relationships.
            Self::copy_project_edges_on(&conn, "PROJECT_INCLUDES_NOTE", &note_additions, 1.0)?;
            Self::copy_project_edges_on(&conn, "PROJECT_INCLUDES_SYMBOL", &symbol_additions, 1.0)?;
            Self::insert_project_topology_edges_on(
                &conn,
                "PROJECT_HAS_COMPONENT",
                &component_additions,
            )?;
            Self::insert_project_topology_edges_on(&conn, "PROJECT_HAS_PARENT", &parent_additions)?;
            for project in projects
                .iter()
                .filter(|project| existing_project_uids.contains(&project.uid))
            {
                Self::merge_project_on(&conn, project)?;
            }
            Self::delete_project_edge_pairs_on(
                &conn,
                "PROJECT_INCLUDES_NOTE",
                "Note",
                &obsolete_note_edges,
            )?;
            Self::delete_project_edge_pairs_on(
                &conn,
                "PROJECT_INCLUDES_SYMBOL",
                "Symbol",
                &obsolete_symbol_edges,
            )?;
            Self::delete_project_edge_pairs_on(
                &conn,
                "PROJECT_HAS_COMPONENT",
                "Project",
                &obsolete_component_edges,
            )?;
            Self::delete_project_edge_pairs_on(
                &conn,
                "PROJECT_HAS_PARENT",
                "Project",
                &obsolete_parent_edges,
            )?;
            for uid in stale_uids {
                // nw-670 re-review N2: a stale project's repo membership is
                // not among the obsolete pairs above; clear it, or the plain
                // DELETE below refuses a node that still has a relationship
                // and the whole materialization fails (instance_id change,
                // merge). Plain DELETE stays: any OTHER surviving edge is
                // still a reason to refuse.
                exec_params(
                    &conn,
                    "MATCH (p:Project {uid: $uid})-[r:PROJECT_INCLUDES_REPO]->() DELETE r",
                    vec![("uid", lbug::Value::String(uid.clone()))],
                )?;
                exec_params(
                    &conn,
                    "MATCH (p:Project {uid: $uid}) DELETE p",
                    vec![("uid", lbug::Value::String(uid.clone()))],
                )?;
            }
            Ok(())
        })();
        let commit_started = std::time::Instant::now();
        let publication = match mutation {
            Ok(()) => self.commit_transaction(&conn).map_err(|error| {
                StoreError::Query(format!("Project materialization commit: {error}"))
            }),
            Err(error) => Err(error),
        };
        tracing::info!(target: "nestweaver_store::materialization_timing",
            phase = "commit", elapsed_ms = commit_started.elapsed().as_secs_f64() * 1000.0,
            success = publication.is_ok(), "project materialization phase");
        let Err(error) = publication else {
            return Ok(ReplaceMaterializedProjectsOutcome {
                disposition: ProjectMutationDisposition::Changed,
            });
        };
        let primary = Self::rollback_project_transaction(&conn, error, "Project materialization");
        drop(conn);
        if !recover_on_failure {
            return Err(ReplaceMaterializedProjectsError::ambiguous(primary));
        }

        let snapshot_note_edges = existing_note_edges.into_iter().collect::<Vec<_>>();
        let snapshot_symbol_edges = existing_symbol_edges.into_iter().collect::<Vec<_>>();
        let snapshot_component_edges = existing_component_edges.into_iter().collect::<Vec<_>>();
        let snapshot_parent_edges = existing_parent_edges.into_iter().collect::<Vec<_>>();
        let snapshot_uids = existing_projects
            .iter()
            .map(|project| project.uid.as_str())
            .collect::<std::collections::HashSet<_>>();
        let introduced_uids = self
            .list_projects()
            .map_err(|probe| {
                ReplaceMaterializedProjectsError::ambiguous(StoreError::Query(format!(
                    "{primary}; Project materialization recovery inventory failed: {probe}"
                )))
            })?
            .into_iter()
            .filter(|project| !snapshot_uids.contains(project.uid.as_str()))
            .map(|project| project.uid)
            .collect::<Vec<_>>();
        match self.replace_materialized_projects_transaction(
            &existing_projects,
            &snapshot_note_edges,
            &snapshot_symbol_edges,
            &snapshot_component_edges,
            &snapshot_parent_edges,
            &introduced_uids,
            false,
        ) {
            Ok(_) => Err(ReplaceMaterializedProjectsError::restored(primary)),
            Err(recovery) => Err(ReplaceMaterializedProjectsError::ambiguous(
                StoreError::Query(format!(
                    "{primary}; Project materialization recovery failed: {}",
                    recovery.primary
                )),
            )),
        }
    }

    fn list_project_edge_pairs(
        &self,
        relationship: &'static str,
    ) -> Result<std::collections::HashSet<(String, String)>, StoreError> {
        let conn = self.conn()?;
        let rows = conn
            .query(&format!(
                "MATCH (p:Project)-[:{relationship}]->(target) RETURN p.uid, target.uid"
            ))
            .map_err(|error| StoreError::Query(format!("list {relationship}: {error}")))?;
        rows.map(|row| {
            let source = match row.first() {
                Some(lbug::Value::String(value)) => value.clone(),
                _ => {
                    return Err(StoreError::Query(format!(
                        "list {relationship}: malformed source uid"
                    )));
                }
            };
            let target = match row.get(1) {
                Some(lbug::Value::String(value)) => value.clone(),
                _ => {
                    return Err(StoreError::Query(format!(
                        "list {relationship}: malformed target uid"
                    )));
                }
            };
            Ok((source, target))
        })
        .collect()
    }

    fn delete_project_edge_pairs_on(
        conn: &crate::db::StoreConnection<'_>,
        relationship: &'static str,
        target_label: &'static str,
        edges: &[(String, String)],
    ) -> Result<(), StoreError> {
        for (source, target) in edges {
            exec_params(
                conn,
                &format!(
                    "MATCH (p:Project {{uid: $source}})-[r:{relationship}]->\
                     (target:{target_label} {{uid: $target}}) DELETE r"
                ),
                vec![
                    ("source", lbug::Value::String(source.clone())),
                    ("target", lbug::Value::String(target.clone())),
                ],
            )?;
        }
        Ok(())
    }

    pub fn insert_project_component_edge(
        &self,
        parent_uid: &str,
        child_uid: &str,
        confidence: f32,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (p:Project {uid: $pid}), (c:Project {uid: $cid}) \
             CREATE (p)-[:PROJECT_HAS_COMPONENT {confidence: $conf}]->(c)",
            vec![
                ("pid", lbug::Value::String(parent_uid.to_string())),
                ("cid", lbug::Value::String(child_uid.to_string())),
                ("conf", lbug::Value::Double(confidence as f64)),
            ],
        )
    }

    pub fn insert_project_parent_edge(
        &self,
        child_uid: &str,
        parent_uid: &str,
        confidence: f32,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        exec_params(
            &conn,
            "MATCH (c:Project {uid: $cid}), (p:Project {uid: $pid}) \
             CREATE (c)-[:PROJECT_HAS_PARENT {confidence: $conf}]->(p)",
            vec![
                ("cid", lbug::Value::String(child_uid.to_string())),
                ("pid", lbug::Value::String(parent_uid.to_string())),
                ("conf", lbug::Value::Double(confidence as f64)),
            ],
        )
    }

    /// Delete all outgoing project edges for the given Project UID atomically.
    ///
    /// This is the rematerialization reset path, so it deliberately preserves
    /// the Project node and incoming parent/component links. Every prepare and
    /// execution error is surfaced and the transaction is explicitly rolled
    /// back. Returns the number of relationships that were present and deleted.
    pub fn delete_project_edges(&self, project_uid: &str) -> Result<usize, StoreError> {
        self.delete_project_edges_with_types(
            project_uid,
            &[
                "PROJECT_INCLUDES_NOTE",
                "PROJECT_INCLUDES_SYMBOL",
                "PROJECT_INCLUDES_REPO",
                "PROJECT_HAS_COMPONENT",
                "PROJECT_HAS_PARENT",
            ],
        )
    }

    fn delete_project_edges_with_types(
        &self,
        project_uid: &str,
        edge_types: &[&str],
    ) -> Result<usize, StoreError> {
        let conn = self.begin_transaction().map_err(|error| {
            StoreError::Query(format!(
                "begin Project edge deletion for {project_uid}: {error}"
            ))
        })?;
        let mutation = (|| {
            let mut deleted = 0usize;
            for edge_type in edge_types {
                let count_query =
                    format!("MATCH (p:Project {{uid: $uid}})-[r:{edge_type}]->() RETURN count(r)");
                let mut count_stmt = conn.prepare(&count_query).map_err(|error| {
                    StoreError::Query(format!(
                        "prepare count for Project edge {edge_type}: {error}"
                    ))
                })?;
                let mut rows = conn
                    .execute(
                        &mut count_stmt,
                        vec![("uid", lbug::Value::String(project_uid.to_string()))],
                    )
                    .map_err(|error| {
                        StoreError::Query(format!(
                            "execute count for Project edge {edge_type}: {error}"
                        ))
                    })?;
                deleted += rows
                    .next()
                    .and_then(|row| match row.first() {
                        Some(lbug::Value::Int64(count)) => usize::try_from(*count).ok(),
                        _ => None,
                    })
                    .unwrap_or_default();
                drop(rows);

                let delete_query =
                    format!("MATCH (p:Project {{uid: $uid}})-[r:{edge_type}]->() DELETE r");
                let mut delete_stmt = conn.prepare(&delete_query).map_err(|error| {
                    StoreError::Query(format!(
                        "prepare delete for Project edge {edge_type}: {error}"
                    ))
                })?;
                conn.execute(
                    &mut delete_stmt,
                    vec![("uid", lbug::Value::String(project_uid.to_string()))],
                )
                .map_err(|error| {
                    StoreError::Query(format!(
                        "execute delete for Project edge {edge_type}: {error}"
                    ))
                })?;
            }
            Ok(deleted)
        })();

        self.finish_project_transaction(&conn, mutation, "Project edge deletion")
    }

    /// Atomically delete a Project node and every incident relationship.
    /// `DETACH DELETE` covers incoming and outgoing edges, including any
    /// future relationship table that can be incident on Project.
    pub fn delete_project_cascade_with_outcome(
        &self,
        project_uid: &str,
    ) -> Result<DeleteProjectCascadeOutcome, DeleteProjectCascadeError> {
        self.delete_project_cascade_with_queries(project_uid, ProjectCascadeQueries::default())
    }

    /// Delete one Project and resolve every legacy transaction disposition to
    /// the common mutation outcome contract. Ambiguous transaction failures
    /// are probed through [`Self::project_exists`], which opens a connection
    /// distinct from the failed transaction connection.
    pub fn delete_project_cascade_classified(
        &self,
        project_uid: &str,
    ) -> Result<MutationOutcome<DeleteProjectCascadeOutcome>, StoreError> {
        let result = self.delete_project_cascade_with_outcome(project_uid);
        Self::classify_project_cascade_result_with_liveness(result, || {
            self.project_exists(project_uid)
        })
    }

    fn classify_project_cascade_result_with_liveness<F>(
        result: Result<DeleteProjectCascadeOutcome, DeleteProjectCascadeError>,
        liveness: F,
    ) -> Result<MutationOutcome<DeleteProjectCascadeOutcome>, StoreError>
    where
        F: FnOnce() -> Result<bool, StoreError>,
    {
        match result {
            Ok(value) => match value.disposition {
                ProjectMutationDisposition::ConfirmedUnchanged
                | ProjectMutationDisposition::ConfirmedRolledBack => Ok(MutationOutcome {
                    disposition: MutationDisposition::ConfirmedNoChange,
                    confirmed_changed: false,
                    value,
                    primary_failure: None,
                    mutation_warnings: Vec::new(),
                }),
                ProjectMutationDisposition::Changed => Ok(MutationOutcome {
                    disposition: MutationDisposition::CommittedComplete,
                    confirmed_changed: true,
                    value,
                    primary_failure: None,
                    mutation_warnings: Vec::new(),
                }),
                ProjectMutationDisposition::Ambiguous => {
                    let synthetic =
                        "Project cascade returned an ambiguous result without an error".to_string();
                    match liveness() {
                        Ok(false) => Ok(MutationOutcome {
                            disposition: MutationDisposition::CommittedComplete,
                            confirmed_changed: true,
                            value,
                            primary_failure: None,
                            mutation_warnings: vec![MutationFailure::new(
                                "project-delete",
                                synthetic,
                            )],
                        }),
                        Ok(true) => Ok(MutationOutcome {
                            disposition: MutationDisposition::ConfirmedNoChange,
                            confirmed_changed: false,
                            value,
                            primary_failure: None,
                            mutation_warnings: Vec::new(),
                        }),
                        Err(probe) => Ok(MutationOutcome {
                            disposition: MutationDisposition::Ambiguous,
                            confirmed_changed: false,
                            value,
                            primary_failure: Some(MutationFailure::new(
                                "project-delete",
                                format!("{synthetic}; Project liveness probe failed: {probe}"),
                            )),
                            mutation_warnings: Vec::new(),
                        }),
                    }
                }
            },
            Err(error) => {
                let value = DeleteProjectCascadeOutcome {
                    project_uid: error.project_uid.clone(),
                    project_name: error.project_name.clone(),
                    disposition: error.disposition,
                };
                let message = error.to_string();
                match error.disposition {
                    ProjectMutationDisposition::ConfirmedUnchanged
                    | ProjectMutationDisposition::ConfirmedRolledBack => {
                        Err(StoreError::Query(message))
                    }
                    ProjectMutationDisposition::Changed => Ok(MutationOutcome {
                        disposition: MutationDisposition::CommittedComplete,
                        confirmed_changed: true,
                        value,
                        primary_failure: None,
                        mutation_warnings: vec![MutationFailure::new("project-delete", message)],
                    }),
                    ProjectMutationDisposition::Ambiguous => match liveness() {
                        Ok(false) => Ok(MutationOutcome {
                            disposition: MutationDisposition::CommittedComplete,
                            confirmed_changed: true,
                            value,
                            primary_failure: None,
                            mutation_warnings: vec![MutationFailure::new(
                                "project-delete",
                                message,
                            )],
                        }),
                        Ok(true) => Err(StoreError::Query(format!(
                            "{message}; exact Project UID remained live"
                        ))),
                        Err(probe) => Ok(MutationOutcome {
                            disposition: MutationDisposition::Ambiguous,
                            confirmed_changed: false,
                            value,
                            primary_failure: Some(MutationFailure::new(
                                "project-delete",
                                format!("{message}; Project liveness probe failed: {probe}"),
                            )),
                            mutation_warnings: Vec::new(),
                        }),
                    },
                }
            }
        }
    }

    fn delete_project_cascade_with_queries(
        &self,
        project_uid: &str,
        queries: ProjectCascadeQueries,
    ) -> Result<DeleteProjectCascadeOutcome, DeleteProjectCascadeError> {
        let conn = self.conn().map_err(|error| DeleteProjectCascadeError {
            project_uid: project_uid.to_string(),
            project_name: None,
            disposition: ProjectMutationDisposition::ConfirmedUnchanged,
            primary: StoreError::Query(format!("open connection before Project cascade: {error}")),
            rollback: None,
        })?;
        if let Err(error) = conn.query(queries.begin) {
            return Err(DeleteProjectCascadeError {
                project_uid: project_uid.to_string(),
                project_name: None,
                disposition: ProjectMutationDisposition::ConfirmedUnchanged,
                primary: StoreError::Query(format!("begin Project cascade: {error}")),
                rollback: None,
            });
        }
        if queries.repeat_begin
            && let Err(error) = conn.query(queries.begin)
        {
            return Err(Self::project_cascade_pre_mutation_error(
                &conn,
                queries.rollback,
                project_uid,
                None,
                StoreError::Query(format!("begin Project cascade: {error}")),
            ));
        }

        let mut lookup = match conn.prepare(queries.lookup) {
            Ok(lookup) => lookup,
            Err(error) => {
                return Err(Self::project_cascade_pre_mutation_error(
                    &conn,
                    queries.rollback,
                    project_uid,
                    None,
                    StoreError::Query(format!("prepare Project lookup: {error}")),
                ));
            }
        };
        let mut rows = match conn.execute(
            &mut lookup,
            vec![("uid", lbug::Value::String(project_uid.to_string()))],
        ) {
            Ok(rows) => rows,
            Err(error) => {
                return Err(Self::project_cascade_pre_mutation_error(
                    &conn,
                    queries.rollback,
                    project_uid,
                    None,
                    StoreError::Query(format!("execute Project lookup: {error}")),
                ));
            }
        };
        let lookup_row = rows.next();
        drop(rows);

        let Some(lookup_row) = lookup_row else {
            let commit = conn.query(queries.commit).and_then(|_| {
                if queries.repeat_commit {
                    conn.query(queries.commit).map(|_| ())
                } else {
                    Ok(())
                }
            });
            return match commit {
                Ok(_) => Ok(DeleteProjectCascadeOutcome {
                    project_uid: project_uid.to_string(),
                    project_name: None,
                    disposition: ProjectMutationDisposition::ConfirmedUnchanged,
                }),
                Err(error) => Err(Self::project_cascade_pre_mutation_error(
                    &conn,
                    queries.rollback,
                    project_uid,
                    None,
                    StoreError::Query(format!("commit read-only Project lookup: {error}")),
                )),
            };
        };
        let returned_uid = match lookup_row.first() {
            Some(lbug::Value::String(returned_uid)) => returned_uid,
            value => {
                return Err(Self::project_cascade_pre_mutation_error(
                    &conn,
                    queries.rollback,
                    project_uid,
                    None,
                    StoreError::Query(format!(
                        "malformed Project lookup UID for {project_uid}: {value:?}"
                    )),
                ));
            }
        };
        if returned_uid != project_uid {
            return Err(Self::project_cascade_pre_mutation_error(
                &conn,
                queries.rollback,
                project_uid,
                None,
                StoreError::Query(format!(
                    "Project lookup UID mismatch: requested {project_uid}, returned {returned_uid}"
                )),
            ));
        }
        let project_name = match lookup_row.get(1) {
            Some(lbug::Value::String(project_name)) => Some(project_name.clone()),
            _ => None,
        };

        let mut delete = match conn.prepare(queries.delete) {
            Ok(delete) => delete,
            Err(error) => {
                return Err(Self::project_cascade_pre_mutation_error(
                    &conn,
                    queries.rollback,
                    project_uid,
                    project_name,
                    StoreError::Query(format!("prepare Project DETACH DELETE: {error}")),
                ));
            }
        };
        let delete_params = if queries.omit_delete_params {
            Vec::new()
        } else {
            vec![("uid", lbug::Value::String(project_uid.to_string()))]
        };
        if let Err(error) = conn.execute(&mut delete, delete_params) {
            let rollback = Self::project_cascade_rollback(&conn, queries.rollback);
            return Err(DeleteProjectCascadeError {
                project_uid: project_uid.to_string(),
                project_name,
                disposition: if rollback.is_none() {
                    ProjectMutationDisposition::ConfirmedRolledBack
                } else {
                    ProjectMutationDisposition::Ambiguous
                },
                primary: StoreError::Query(format!("execute Project DETACH DELETE: {error}")),
                rollback,
            });
        }

        let commit = conn.query(queries.commit).and_then(|_| {
            if queries.repeat_commit {
                conn.query(queries.commit).map(|_| ())
            } else {
                Ok(())
            }
        });
        match commit {
            Ok(_) => Ok(DeleteProjectCascadeOutcome {
                project_uid: project_uid.to_string(),
                project_name,
                disposition: ProjectMutationDisposition::Changed,
            }),
            Err(error) => Err(DeleteProjectCascadeError {
                project_uid: project_uid.to_string(),
                project_name,
                // A COMMIT error after a mutation is ambiguous even when a
                // best-effort rollback subsequently reports success.
                disposition: ProjectMutationDisposition::Ambiguous,
                primary: StoreError::Query(format!("commit Project cascade: {error}")),
                rollback: Self::project_cascade_rollback(&conn, queries.rollback),
            }),
        }
    }

    fn project_cascade_pre_mutation_error(
        conn: &crate::db::StoreConnection<'_>,
        rollback_query: &str,
        project_uid: &str,
        project_name: Option<String>,
        primary: StoreError,
    ) -> DeleteProjectCascadeError {
        DeleteProjectCascadeError {
            project_uid: project_uid.to_string(),
            project_name,
            disposition: ProjectMutationDisposition::ConfirmedUnchanged,
            primary,
            rollback: Self::project_cascade_rollback(conn, rollback_query),
        }
    }

    fn project_cascade_rollback(
        conn: &crate::db::StoreConnection<'_>,
        rollback_query: &str,
    ) -> Option<StoreError> {
        conn.query(rollback_query)
            .err()
            .map(|error| StoreError::Query(format!("rollback Project cascade: {error}")))
    }

    #[cfg(test)]
    fn delete_project_cascade_with_faults(
        &self,
        project_uid: &str,
        faults: ProjectCascadeFaults,
    ) -> Result<DeleteProjectCascadeOutcome, DeleteProjectCascadeError> {
        let mut queries = ProjectCascadeQueries::default();
        if faults.begin {
            queries.repeat_begin = true;
        }
        if faults.lookup {
            queries.lookup = "INJECTED LOOKUP FAILURE";
        }
        if faults.lookup_uid_mismatch {
            queries.lookup = "MATCH (p:Project {uid: $uid}) RETURN 'proj:txn:unexpected', p.name";
        }
        if faults.lookup_uid_malformed {
            queries.lookup = "MATCH (p:Project {uid: $uid}) RETURN 42, p.name";
        }
        if faults.lookup_name_malformed {
            queries.lookup = "MATCH (p:Project {uid: $uid}) RETURN p.uid, 42";
        }
        if faults.before_mutation {
            queries.delete = "INJECTED BEFORE MUTATION FAILURE";
        }
        queries.omit_delete_params = faults.detach;
        if faults.commit {
            queries.repeat_commit = true;
        }
        if faults.rollback {
            queries.rollback = "INJECTED ROLLBACK FAILURE";
        }
        self.delete_project_cascade_with_queries(project_uid, queries)
    }

    fn finish_project_transaction<T>(
        &self,
        conn: &crate::db::StoreConnection<'_>,
        mutation: Result<T, StoreError>,
        operation: &str,
    ) -> Result<T, StoreError> {
        match mutation {
            Ok(value) => match self.commit_transaction(conn) {
                Ok(()) => Ok(value),
                Err(error) => {
                    let commit_error = StoreError::Query(format!("{operation} commit: {error}"));
                    Err(Self::rollback_project_transaction(
                        conn,
                        commit_error,
                        operation,
                    ))
                }
            },
            Err(error) => Err(Self::rollback_project_transaction(conn, error, operation)),
        }
    }

    fn rollback_project_transaction(
        conn: &crate::db::StoreConnection<'_>,
        error: StoreError,
        operation: &str,
    ) -> StoreError {
        match conn.query("ROLLBACK") {
            Ok(_) => error,
            Err(rollback_error)
                if rollback_error
                    .to_string()
                    .contains("No active transaction for ROLLBACK") =>
            {
                // LadybugDB automatically rolls back and clears a manual
                // transaction when a statement throws. The explicit rollback
                // is therefore idempotent from NestWeaver's perspective.
                error
            }
            Err(rollback_error) => StoreError::Query(format!(
                "{error}; {operation} rollback failed: {rollback_error}"
            )),
        }
    }

    /// Delete the Project node itself (and any remaining edges).
    pub fn delete_project_node(&self, project_uid: &str) -> Result<(), StoreError> {
        self.delete_project_cascade_with_outcome(project_uid)
            .map_err(|error| StoreError::Query(error.to_string()))?;
        Ok(())
    }

    /// Count notes belonging to a vault.
    fn vault_note_count(&self, vault_uid: &str) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let safe_vid = vault_uid.replace('\'', "\\'");
        let rows = conn
            .query(&format!(
                "MATCH (n:Note) WHERE n.vault_uid = '{safe_vid}' RETURN count(n)"
            ))
            .map_err(|e| StoreError::Query(format!("count notes: {e}")))?;
        Ok(rows
            .filter_map(|row| {
                row.first().and_then(|v| match v {
                    lbug::Value::Int64(n) => Some(*n as usize),
                    _ => None,
                })
            })
            .next()
            .unwrap_or(0))
    }

    /// Migrate all child nodes (notes, headings, sections, tags) from one
    /// vault to a new vault with a different UID and instance_id. The old
    /// vault is cascade-deleted and a new vault is created in its place,
    /// preserving all node data and structural edges (NOTE_HAS_HEADING,
    /// NOTE_HAS_SECTION, NOTE_TAGGED_WITH, SECTION_TAGGED_WITH).
    ///
    /// Cross-domain edges (WIKILINK_TO_NOTE, WIKILINK_TO_HEADING,
    /// REFERENCES_CODE_*) are NOT preserved — they are rebuilt by
    /// `discover_cross_domain_links` / `index_markdown_directory` on the
    /// next `brain add` invocation.
    ///
    /// Uses the LadybugDB-compatible DETACH DELETE + re-CREATE pattern
    /// since SET is not supported for property updates.
    /// Read wikilink edges that ORIGINATE in `vault_uid`, as
    /// `(section_uid, target_uid, confidence, display)`.
    ///
    /// `rel` is the relationship name and `dst` the destination pattern, so one
    /// helper serves both WIKILINK_TO_NOTE and WIKILINK_TO_HEADING. Best-effort:
    /// a missing table yields an empty vec rather than an error, matching how
    /// the cascade treats these tables.
    pub fn wikilink_edges_for_vault(
        &self,
        vault_uid: &str,
        rel: &str,
        dst: &str,
    ) -> Result<Vec<WikilinkEdgeRecord>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (n:Note {{vault_uid: $vid}})-[:NOTE_HAS_SECTION]->(s:Section)-[r:{rel}]->({dst}) \
             RETURN s.uid, dst.uid, r.confidence, r.display, r.target"
        );
        let mut stmt = match conn.prepare(&q) {
            Ok(stmt) => stmt,
            Err(e) => {
                tracing::trace!("wikilink_edges_for_vault: prepare {rel} skipped: {e}");
                return Ok(Vec::new());
            }
        };
        let result = match conn.execute(
            &mut stmt,
            vec![("vid", lbug::Value::String(vault_uid.to_string()))],
        ) {
            Ok(result) => result,
            Err(e) => {
                tracing::trace!("wikilink_edges_for_vault: execute {rel} skipped: {e}");
                return Ok(Vec::new());
            }
        };
        Ok(result
            .filter_map(|row| {
                let display = crate::read::extract_string(&row, 3).unwrap_or_default();
                let target = crate::read::extract_string(&row, 4).unwrap_or_default();
                Some((
                    crate::read::extract_string(&row, 0).ok()?,
                    crate::read::extract_string(&row, 1).ok()?,
                    row.get(2)
                        .and_then(|v| match v {
                            lbug::Value::Double(d) => Some(*d as f32),
                            lbug::Value::Float(f) => Some(*f),
                            _ => None,
                        })
                        .unwrap_or(0.0),
                    display.clone(),
                    // nw-122: `target` is empty on rows written before the
                    // column existed; readers fall back to `display`, which is
                    // exactly what those rows have always carried.
                    if target.is_empty() { display } else { target },
                ))
            })
            .collect())
    }

    /// Read every UnresolvedWikilink row as
    /// `(uid, source_note_uid, source_path, source_title, wikilink_text)`.
    /// Callers filter by source note. Best-effort on a missing table.
    pub fn all_unresolved_wikilinks(&self) -> Result<Vec<UnresolvedWikilinkRecord>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (u:UnresolvedWikilink) \
                 RETURN u.uid, u.source_note_uid, u.source_path, u.source_title, u.wikilink_text";
        let result = match conn.query(q) {
            Ok(result) => result,
            Err(e) => {
                tracing::trace!("all_unresolved_wikilinks skipped: {e}");
                return Ok(Vec::new());
            }
        };
        Ok(result
            .filter_map(|row| {
                Some((
                    crate::read::extract_string(&row, 0).ok()?,
                    crate::read::extract_string(&row, 1).ok()?,
                    crate::read::extract_string(&row, 2).unwrap_or_default(),
                    crate::read::extract_string(&row, 3).unwrap_or_default(),
                    crate::read::extract_string(&row, 4).unwrap_or_default(),
                ))
            })
            .collect())
    }

    pub fn reparent_vault(
        &self,
        old_vault_uid: &str,
        new_vault_uid: &str,
        new_instance_id: &str,
    ) -> Result<ReparentVaultResult, StoreError> {
        // 1. Read the old vault metadata.
        let old_vault = self
            .list_vaults(None)?
            .into_iter()
            .find(|v| v.uid == old_vault_uid)
            .ok_or_else(|| StoreError::Query(format!("vault not found: {old_vault_uid}")))?;

        // 2. Read all children and edges before deletion.
        let notes = self.list_notes(Some(old_vault_uid))?;
        let headings = self.list_headings_by_vault(old_vault_uid)?;
        let sections = self.list_sections_by_vault(old_vault_uid)?;
        let tags = self.list_tags(Some(old_vault_uid))?;

        // Capture note-tag edges before cascade destroys them.
        let note_tag_edges: Vec<(String, String)> = {
            let conn = self.conn()?;
            let q = "MATCH (n:Note {vault_uid: $vid})-[:NOTE_TAGGED_WITH]->(t:Tag) \
                     RETURN n.uid, t.uid";
            let mut stmt = conn
                .prepare(q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let result = conn
                .execute(
                    &mut stmt,
                    vec![("vid", lbug::Value::String(old_vault_uid.to_string()))],
                )
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            result
                .filter_map(|row| {
                    let nuid = crate::read::extract_string(&row, 0).ok()?;
                    let tuid = crate::read::extract_string(&row, 1).ok()?;
                    Some((nuid, tuid))
                })
                .collect()
        };

        // Capture section-tag edges before cascade destroys them.
        let section_tag_edges: Vec<(String, String)> = {
            let conn = self.conn()?;
            let q = "MATCH (n:Note {vault_uid: $vid})-[:NOTE_HAS_SECTION]->(s:Section)-[:SECTION_TAGGED_WITH]->(t:Tag) \
                     RETURN s.uid, t.uid";
            let mut stmt = conn
                .prepare(q)
                .map_err(|e| StoreError::Query(format!("prepare section_tag edges: {e}")))?;
            let result = conn
                .execute(
                    &mut stmt,
                    vec![("vid", lbug::Value::String(old_vault_uid.to_string()))],
                )
                .map_err(|e| StoreError::Query(format!("execute section_tag edges: {e}")))?;
            result
                .filter_map(|row| {
                    let suid = crate::read::extract_string(&row, 0).ok()?;
                    let tuid = crate::read::extract_string(&row, 1).ok()?;
                    Some((suid, tuid))
                })
                .collect()
        };

        let result = ReparentVaultResult {
            notes_migrated: notes.len(),
            headings_migrated: headings.len(),
            sections_migrated: sections.len(),
            tags_migrated: tags.len(),
        };

        // Prepare all replacement rows before opening the transaction. The
        // delete and every insert below share one commit so a crash or write
        // error cannot leave both the old and new vault roots absent.
        let reparented_notes: Vec<Note> = notes
            .into_iter()
            .map(|n| Note {
                vault_uid: new_vault_uid.to_string(),
                ..n
            })
            .collect();
        let vault_note_edges: Vec<(&str, &str)> = reparented_notes
            .iter()
            .map(|n| (new_vault_uid, n.uid.as_str()))
            .collect();
        let note_heading_edges: Vec<(&str, &str)> = headings
            .iter()
            .map(|h| (h.note_uid.as_str(), h.uid.as_str()))
            .collect();
        let note_section_edges: Vec<(&str, &str)> = sections
            .iter()
            .map(|s| (s.note_uid.as_str(), s.uid.as_str()))
            .collect();
        let heading_section_edges: Vec<(&str, &str)> = sections
            .iter()
            .filter_map(|s| {
                s.heading_uid
                    .as_ref()
                    .map(|huid| (huid.as_str(), s.uid.as_str()))
            })
            .collect();
        // Capture the wikilink graph before the cascade destroys it (nw-112).
        //
        // Every other child and edge above is captured and re-inserted, but
        // wikilinks were not — so `instance merge` reparented a vault and
        // silently wiped the note-to-note link graph, 2,067 edges to 0 on the
        // real brain, while reporting success. Backlinks, broken-link detection
        // and the graph view all went empty with no warning.
        //
        // Edges are keyed on section/note/heading UIDs, none of which change
        // here, so restoring them verbatim is sufficient. A link whose TARGET
        // lives in another vault is preserved too: that node is untouched by
        // this cascade.
        let wikilink_to_note: Vec<WikilinkEdgeRecord> =
            self.wikilink_edges_for_vault(old_vault_uid, "WIKILINK_TO_NOTE", "dst:Note")?;
        let wikilink_to_heading: Vec<WikilinkEdgeRecord> =
            self.wikilink_edges_for_vault(old_vault_uid, "WIKILINK_TO_HEADING", "dst:Heading")?;

        // `delete_vault_cascade` removes UnresolvedWikilink rows whose source
        // note belongs to this vault (its step 5), so they need restoring as
        // well or `broken-links` comes back empty after a merge.
        // UIDs are unchanged by reparenting (only vault_uid moves), so the
        // reparented list identifies the same notes.
        let note_uid_set: std::collections::HashSet<&str> =
            reparented_notes.iter().map(|n| n.uid.as_str()).collect();
        let unresolved: Vec<UnresolvedWikilinkRecord> = self
            .all_unresolved_wikilinks()?
            .into_iter()
            .filter(|(_, source_note_uid, _, _, _)| note_uid_set.contains(source_note_uid.as_str()))
            .collect();

        let reparented_tags: Vec<Tag> = tags
            .into_iter()
            .map(|t| Tag {
                vault_uid: new_vault_uid.to_string(),
                ..t
            })
            .collect();
        let nt_edges: Vec<(&str, &str)> = note_tag_edges
            .iter()
            .map(|(nuid, tuid)| (nuid.as_str(), tuid.as_str()))
            .collect();
        let st_edges: Vec<(&str, &str)> = section_tag_edges
            .iter()
            .map(|(suid, tuid)| (suid.as_str(), tuid.as_str()))
            .collect();

        let txn = self.begin_transaction()?;
        let conn = &txn;
        // 3. Delete old vault and all its children.
        Self::delete_vault_cascade_on(conn, old_vault_uid)?;

        // 4. Create new vault with updated UID and instance_id.
        exec_params(
            conn,
            "CREATE (:Vault {uid: $uid, name: $name, root_path: $rp, instance_id: $iid})",
            vec![
                ("uid", lbug::Value::String(new_vault_uid.to_string())),
                ("name", lbug::Value::String(old_vault.name)),
                ("rp", lbug::Value::String(old_vault.root_path)),
                ("iid", lbug::Value::String(new_instance_id.to_string())),
            ],
        )?;

        // 5. Re-insert notes with updated vault_uid and restore their edges.
        Self::batch_insert_notes_on(conn, &reparented_notes)?;
        Self::batch_insert_vault_note_edges_on(conn, &vault_note_edges)?;

        // 6. Re-insert headings and their edges (note_uid stays the same).
        Self::batch_insert_headings_on(conn, &headings)?;
        Self::batch_insert_note_heading_edges_on(conn, &note_heading_edges)?;

        // 7. Re-insert sections and their edges (note_uid stays the same).
        Self::batch_insert_sections_on(conn, &sections)?;
        Self::batch_insert_note_section_edges_on(conn, &note_section_edges)?;
        if !heading_section_edges.is_empty() {
            Self::batch_insert_heading_section_edges_on(conn, &heading_section_edges)?;
        }

        // 8. Re-insert tags with updated vault_uid and restore tag edges.
        Self::batch_insert_tags_on(conn, &reparented_tags)?;
        if !nt_edges.is_empty() {
            Self::batch_insert_note_tag_edges_on(conn, &nt_edges)?;
        }
        if !st_edges.is_empty() {
            Self::batch_insert_section_tag_edges_on(conn, &st_edges)?;
        }

        // 9. Restore the wikilink graph. Runs last: the edges reference
        //    sections, notes and headings, all of which are back in place by
        //    now (nw-112).
        let wl_note: Vec<(&str, &str, f32, &str, &str)> = wikilink_to_note
            .iter()
            .map(|(src, dst, conf, disp, tgt)| {
                (
                    src.as_str(),
                    dst.as_str(),
                    *conf,
                    disp.as_str(),
                    tgt.as_str(),
                )
            })
            .collect();
        if !wl_note.is_empty() {
            Self::batch_insert_wikilink_to_note_edges_on(conn, &wl_note)?;
        }
        let wl_heading: Vec<(&str, &str, f32, &str, &str)> = wikilink_to_heading
            .iter()
            .map(|(src, dst, conf, disp, tgt)| {
                (
                    src.as_str(),
                    dst.as_str(),
                    *conf,
                    disp.as_str(),
                    tgt.as_str(),
                )
            })
            .collect();
        if !wl_heading.is_empty() {
            Self::batch_insert_wikilink_to_heading_edges_on(conn, &wl_heading)?;
        }
        if !unresolved.is_empty() {
            Self::batch_insert_unresolved_wikilinks_on(conn, &unresolved)?;
        }

        self.commit_transaction(&txn)?;

        Ok(result)
    }

    /// Enumerate every authored extension UID that changes when `from` is
    /// merged into `to`.
    ///
    /// Every instance-derived UID that the merge invalidates is represented:
    /// Repo, File, Service, Symbol, Vault, and Project. File, Service, and
    /// Symbol rows are deleted during the merge and require re-indexing, so
    /// their predicted target UIDs are computed before deletion. Sorting makes
    /// collision and dedup handling deterministic when multiple source rows
    /// map to one destination.
    pub fn plan_instance_uid_remaps(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Vec<InstanceUidRemap>, StoreError> {
        Ok(self.plan_instance_uid_migration(from, to)?.remaps)
    }

    /// Plan UID remaps together with semantic handoffs for rows that indexing
    /// recreates. Handoffs are source-UID sorted and bind the predicted UID to
    /// an instance-independent identity used after publication.
    pub fn plan_instance_uid_migration(
        &self,
        from: &str,
        to: &str,
    ) -> Result<InstanceUidMigrationPlan, StoreError> {
        if from == to {
            return Err(StoreError::Query(format!(
                "source and target instance IDs must differ (both were {from:?})"
            )));
        }

        let mut remaps = Vec::new();
        let mut handoffs = Vec::new();
        let mut repo_recoveries = Vec::new();
        let mut vault_recoveries = Vec::new();
        let mut project_recoveries = Vec::new();
        // The LadybugDB Cypher subset does not support a MATCH subquery in an
        // `IN` predicate, so enumerate once and scope by each source Repo UID.
        let services = self.list_services(None)?;
        for repo in self.list_repos(Some(from))? {
            let destination_repo_uid = repo_uid(to, &repo.url);
            remaps.push(InstanceUidRemap {
                source_uid: repo.uid.clone(),
                destination_uid: destination_repo_uid.clone(),
            });
            repo_recoveries.push(InstanceRepoRecovery {
                source_uid: repo.uid.clone(),
                destination_uid: destination_repo_uid.clone(),
                url: repo.url.clone(),
                staleness_commits_behind: repo.staleness_commits_behind,
                name: repo.name.clone(),
                root_path: repo.root_path.clone(),
            });
            for (source_uid, path) in self.list_files_by_repo(&repo.uid)? {
                let destination_uid = file_uid(&destination_repo_uid, &path);
                remaps.push(InstanceUidRemap {
                    source_uid: source_uid.clone(),
                    destination_uid: destination_uid.clone(),
                });
                handoffs.push(InstanceUidHandoff {
                    source_uid,
                    predicted_destination_uid: destination_uid,
                    identity: InstanceUidHandoffIdentity::File {
                        destination_repo_uid: destination_repo_uid.clone(),
                        path,
                    },
                });
            }
            for symbol in self.lookup_symbols_by_repo(&repo.uid)? {
                let destination_uid = symbol_uid_with_ordinal(
                    &destination_repo_uid,
                    &symbol.file_path,
                    &symbol.name,
                    symbol.start_line,
                    symbol_uid_ordinal(&symbol.uid),
                );
                remaps.push(InstanceUidRemap {
                    source_uid: symbol.uid.clone(),
                    destination_uid: destination_uid.clone(),
                });
                handoffs.push(InstanceUidHandoff {
                    source_uid: symbol.uid,
                    predicted_destination_uid: destination_uid,
                    identity: InstanceUidHandoffIdentity::Symbol {
                        destination_repo_uid: destination_repo_uid.clone(),
                        canonical_id: symbol.canonical_id,
                        file_path: symbol.file_path,
                        name: symbol.name,
                        kind: symbol.kind.to_string(),
                    },
                });
            }
            for service in services
                .iter()
                .filter(|service| service.repo_uid == repo.uid)
            {
                let destination_uid = service_uid(&destination_repo_uid, &service.name);
                remaps.push(InstanceUidRemap {
                    source_uid: service.uid.clone(),
                    destination_uid: destination_uid.clone(),
                });
                handoffs.push(InstanceUidHandoff {
                    source_uid: service.uid.clone(),
                    predicted_destination_uid: destination_uid,
                    identity: InstanceUidHandoffIdentity::Service {
                        destination_repo_uid: destination_repo_uid.clone(),
                        name: service.name.clone(),
                    },
                });
            }
        }
        for vault in self.list_vaults(Some(from))? {
            let destination_uid = vault_uid(to, &vault.root_path);
            remaps.push(InstanceUidRemap {
                source_uid: vault.uid.clone(),
                destination_uid: destination_uid.clone(),
            });
            vault_recoveries.push(InstanceVaultRecovery {
                source_uid: vault.uid,
                destination_uid,
                name: vault.name,
                root_path: vault.root_path,
            });
        }
        for project_merge in self.plan_instance_project_merges(from, to)? {
            if let Some(source_uid) = project_merge.recovery_source_uid.clone() {
                project_recoveries.push(InstanceProjectRecovery {
                    source_uid,
                    destination_uid: project_merge.winner.uid.clone(),
                    name: project_merge.winner.name.clone(),
                    summary: project_merge.winner.summary.clone(),
                });
            }
            remaps.extend(project_merge.remaps);
        }
        remaps.sort();
        remaps.dedup();
        handoffs.sort();
        handoffs.dedup();
        repo_recoveries.sort();
        repo_recoveries.dedup();
        vault_recoveries.sort();
        vault_recoveries.dedup();
        project_recoveries.sort();
        project_recoveries.dedup();
        Ok(InstanceUidMigrationPlan {
            remaps,
            handoffs,
            repo_recoveries,
            vault_recoveries,
            project_recoveries,
        })
    }

    /// Restore target Repo roots whose source row was committed deleted before
    /// the corresponding target insert. The empty indexed SHA makes the
    /// recovered root explicitly require a full re-index.
    pub fn recover_missing_instance_repos(
        &self,
        to: &str,
        recoveries: &[InstanceRepoRecovery],
    ) -> Result<usize, StoreError> {
        let mut restored = 0;
        for recovery in recoveries {
            if repo_uid(to, &recovery.url) != recovery.destination_uid {
                return Err(StoreError::Query(format!(
                    "repo recovery destination is not deterministic: {}",
                    recovery.destination_uid
                )));
            }
            if self.lookup_repo(&recovery.source_uid)?.is_some()
                || self.lookup_repo(&recovery.destination_uid)?.is_some()
            {
                continue;
            }
            self.insert_repo(&Repo {
                uid: recovery.destination_uid.clone(),
                url: recovery.url.clone(),
                indexed_sha: String::new(),
                staleness_commits_behind: recovery.staleness_commits_behind,
                instance_id: to.to_string(),
                name: recovery.name.clone(),
                root_path: recovery.root_path.clone(),
            })?;
            restored += 1;
        }
        Ok(restored)
    }

    /// Restore target Repo, Vault, and Project roots whose source row was
    /// committed deleted before the corresponding target insert. Recovered
    /// code and Vault roots are intentionally empty and require re-indexing.
    pub fn recover_missing_instance_roots(
        &self,
        to: &str,
        repo_recoveries: &[InstanceRepoRecovery],
        vault_recoveries: &[InstanceVaultRecovery],
        project_recoveries: &[InstanceProjectRecovery],
    ) -> Result<usize, StoreError> {
        let mut restored = self.recover_missing_instance_repos(to, repo_recoveries)?;
        for recovery in vault_recoveries {
            if vault_uid(to, &recovery.root_path) != recovery.destination_uid {
                return Err(StoreError::Query(format!(
                    "vault recovery destination is not deterministic: {}",
                    recovery.destination_uid
                )));
            }
            if !self.list_vaults(None)?.iter().any(|vault| {
                vault.uid == recovery.source_uid || vault.uid == recovery.destination_uid
            }) {
                self.insert_vault(&Vault {
                    uid: recovery.destination_uid.clone(),
                    name: recovery.name.clone(),
                    root_path: recovery.root_path.clone(),
                    instance_id: to.to_string(),
                })?;
                restored += 1;
            }
        }
        for recovery in project_recoveries {
            if project_uid(to, &recovery.name) != recovery.destination_uid {
                return Err(StoreError::Query(format!(
                    "project recovery destination is not deterministic: {}",
                    recovery.destination_uid
                )));
            }
            if !self.list_projects()?.iter().any(|project| {
                project.uid == recovery.source_uid || project.uid == recovery.destination_uid
            }) {
                self.insert_project(&Project {
                    uid: recovery.destination_uid.clone(),
                    name: recovery.name.clone(),
                    summary: recovery.summary.clone(),
                    instance_id: to.to_string(),
                })?;
                restored += 1;
            }
        }
        Ok(restored)
    }

    fn instance_merge_node_exists(&self, label: &str, uid: &str) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let query = format!("MATCH (n:{label} {{uid: $uid}}) RETURN n.uid");
        let mut statement = conn
            .prepare(&query)
            .map_err(|error| StoreError::Query(format!("prepare {label} liveness: {error}")))?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![("uid", lbug::Value::String(uid.to_string()))],
            )
            .map_err(|error| StoreError::Query(format!("execute {label} liveness: {error}")))?;
        Ok(rows.next().is_some())
    }

    /// Prove whether an exact, previously journaled UID remap plan is still
    /// prepared, has a provably-applied prefix/subset, or is fully applied.
    /// Current mappings must be an exact subset of the journal, and every
    /// missing mapping must independently prove source absence plus a live
    /// destination (or destination root). Extras and contradictions fail closed.
    pub fn verify_instance_uid_remap_plan_state(
        &self,
        from: &str,
        to: &str,
        expected: &[InstanceUidRemap],
    ) -> Result<InstanceUidRemapPlanState, StoreError> {
        if expected.is_empty() {
            return Err(StoreError::Query(
                "cannot verify an empty instance UID remap plan".to_string(),
            ));
        }
        let current = self.plan_instance_uid_remaps(from, to)?;
        if current == expected {
            return Ok(InstanceUidRemapPlanState::Prepared);
        }
        let expected_set: std::collections::BTreeSet<_> = expected.iter().cloned().collect();
        if expected_set.len() != expected.len() {
            return Err(StoreError::Query(
                "journaled instance UID remap plan contains duplicates".to_string(),
            ));
        }
        for mapping in &current {
            if !expected_set.contains(mapping) {
                return Err(StoreError::Query(format!(
                    "current graph remap is extra or contradicts the journaled plan: {} -> {}",
                    mapping.source_uid, mapping.destination_uid
                )));
            }
        }

        let current_set: std::collections::BTreeSet<_> = current.iter().cloned().collect();
        let mut missing_root_destinations = std::collections::BTreeSet::new();
        for mapping in expected
            .iter()
            .filter(|mapping| !current_set.contains(*mapping))
        {
            let root_label = if mapping.source_uid.starts_with("repo:")
                && mapping.destination_uid.starts_with("repo:")
            {
                Some("Repo")
            } else if mapping.source_uid.starts_with("vlt:")
                && mapping.destination_uid.starts_with("vlt:")
            {
                Some("Vault")
            } else if mapping.source_uid.starts_with("proj:")
                && mapping.destination_uid.starts_with("proj:")
            {
                Some("Project")
            } else {
                None
            };
            if let Some(root_label) = root_label {
                let source_live =
                    self.instance_merge_node_exists(root_label, &mapping.source_uid)?;
                let destination_live =
                    self.instance_merge_node_exists(root_label, &mapping.destination_uid)?;
                if !source_live && !destination_live {
                    missing_root_destinations.insert(mapping.destination_uid.clone());
                }
            }
        }
        for mapping in expected
            .iter()
            .filter(|mapping| !current_set.contains(*mapping))
        {
            let (source_label, destination_label, destination_root) =
                if mapping.source_uid.starts_with("repo:")
                    && mapping.destination_uid.starts_with("repo:")
                {
                    ("Repo", "Repo", mapping.destination_uid.clone())
                } else if mapping.source_uid.starts_with("proj:")
                    && mapping.destination_uid.starts_with("proj:")
                {
                    ("Project", "Project", mapping.destination_uid.clone())
                } else if mapping.source_uid.starts_with("vlt:")
                    && mapping.destination_uid.starts_with("vlt:")
                {
                    ("Vault", "Vault", mapping.destination_uid.clone())
                } else if mapping.source_uid.starts_with("svc:repo:")
                    && mapping.destination_uid.starts_with("svc:repo:")
                {
                    let parts: Vec<&str> = mapping.destination_uid.split(':').collect();
                    if parts.len() != 5 {
                        return Err(StoreError::Query(
                            "journaled Service remap has invalid destination UID".to_string(),
                        ));
                    }
                    ("Service", "Repo", format!("repo:{}:{}", parts[2], parts[3]))
                } else if mapping.source_uid.starts_with("file:repo:")
                    && mapping.destination_uid.starts_with("file:repo:")
                {
                    let parts: Vec<&str> = mapping.destination_uid.split(':').collect();
                    if parts.len() != 5 {
                        return Err(StoreError::Query(
                            "journaled File remap has invalid destination UID".to_string(),
                        ));
                    }
                    ("File", "Repo", format!("repo:{}:{}", parts[2], parts[3]))
                } else if mapping.source_uid.starts_with("sym:repo:")
                    && mapping.destination_uid.starts_with("sym:repo:")
                {
                    let parts: Vec<&str> = mapping.destination_uid.split(':').collect();
                    if parts.len() != 7 {
                        return Err(StoreError::Query(
                            "journaled Symbol remap has invalid destination UID".to_string(),
                        ));
                    }
                    ("Symbol", "Repo", format!("repo:{}:{}", parts[2], parts[3]))
                } else {
                    return Err(StoreError::Query(
                        "journaled remap changes node kind or uses an unsupported UID".to_string(),
                    ));
                };
            if self.instance_merge_node_exists(source_label, &mapping.source_uid)? {
                return Err(StoreError::Query(format!(
                    "journaled source node still exists after non-matching plan: {}",
                    mapping.source_uid
                )));
            }
            if !self.instance_merge_node_exists(destination_label, &destination_root)?
                && !missing_root_destinations.contains(&destination_root)
            {
                return Err(StoreError::Query(format!(
                    "journaled destination root does not exist: {destination_root}"
                )));
            }
        }
        if current.is_empty() && missing_root_destinations.is_empty() {
            Ok(InstanceUidRemapPlanState::Applied)
        } else {
            Ok(InstanceUidRemapPlanState::PartiallyApplied)
        }
    }

    /// Rewrite `instance_id` on all Vault, Repo, and Project nodes that
    /// match `from` to `to`. Returns a [`MergeResult`] with counts and
    /// details about any vaults whose notes were discarded during collision
    /// resolution (when two instances have vaults at the same root_path,
    /// the vault with fewer notes loses).
    ///
    /// Uses [`reparent_vault`] to preserve notes in the winning vault.
    pub fn merge_instance_ids(&self, from: &str, to: &str) -> Result<MergeResult, StoreError> {
        Self::legacy_mutation_result(self.merge_instance_ids_with_outcome(from, to))
    }

    /// Merge two instance IDs and classify failures against the exact remap
    /// plan captured before the first graph mutation.
    pub fn merge_instance_ids_with_outcome(
        &self,
        from: &str,
        to: &str,
    ) -> Result<MutationOutcome<MergeResult>, StoreError> {
        if from == to {
            return Err(StoreError::Query(format!(
                "source and target instance IDs must differ (both were {from:?})"
            )));
        }
        let plan = self.plan_instance_uid_remaps(from, to)?;
        self.merge_instance_ids_with_plan_inner(from, to, &plan, MergeInstanceFaults::default())
    }

    /// Classified merge using the caller's durable exact remap plan. This is
    /// the recovery-safe entry point for journal-backed daemon operations.
    pub fn merge_instance_ids_with_plan_outcome(
        &self,
        from: &str,
        to: &str,
        expected_plan: &[InstanceUidRemap],
    ) -> Result<MutationOutcome<MergeResult>, StoreError> {
        self.merge_instance_ids_with_plan_inner(
            from,
            to,
            expected_plan,
            MergeInstanceFaults::default(),
        )
    }

    #[cfg(test)]
    fn merge_instance_ids_with_plan_and_faults(
        &self,
        from: &str,
        to: &str,
        expected_plan: &[InstanceUidRemap],
        faults: MergeInstanceFaults,
    ) -> Result<MutationOutcome<MergeResult>, StoreError> {
        self.merge_instance_ids_with_plan_inner(from, to, expected_plan, faults)
    }

    fn merge_instance_ids_with_plan_inner(
        &self,
        from: &str,
        to: &str,
        expected_plan: &[InstanceUidRemap],
        faults: MergeInstanceFaults,
    ) -> Result<MutationOutcome<MergeResult>, StoreError> {
        if from == to {
            return Err(StoreError::Query(format!(
                "source and target instance IDs must differ (both were {from:?})"
            )));
        }
        if expected_plan.is_empty() {
            if self.plan_instance_uid_remaps(from, to)?.is_empty() {
                return Ok(MutationOutcome {
                    disposition: MutationDisposition::ConfirmedNoChange,
                    confirmed_changed: false,
                    value: MergeResult::default(),
                    primary_failure: None,
                    mutation_warnings: Vec::new(),
                });
            }
            return Err(StoreError::Query(
                "durable instance merge plan is empty but source rows remain".to_string(),
            ));
        }

        let initial_state = match self.verify_instance_uid_remap_plan_state(from, to, expected_plan)
        {
            Ok(state) => state,
            Err(error) => {
                return Ok(MutationOutcome {
                    disposition: MutationDisposition::Ambiguous,
                    confirmed_changed: false,
                    value: MergeResult::default(),
                    primary_failure: Some(MutationFailure::new(
                        "merge-preflight",
                        format!("exact merge plan verification failed: {error}"),
                    )),
                    mutation_warnings: Vec::new(),
                });
            }
        };
        if initial_state == InstanceUidRemapPlanState::Applied {
            // An idempotent re-run of an already-applied plan. The graph needs
            // nothing; the RECORD may still name the merged-away instance, and
            // this is the only route that would otherwise never converge it.
            let mut mutation_warnings = Vec::new();
            self.converge_merged_instance_identity(from, to, &mut mutation_warnings);
            return Ok(MutationOutcome {
                disposition: MutationDisposition::CommittedComplete,
                confirmed_changed: true,
                value: MergeResult::default(),
                primary_failure: None,
                mutation_warnings,
            });
        }
        let mut confirmed_changed = initial_state == InstanceUidRemapPlanState::PartiallyApplied;
        let mut value = MergeResult::default();
        let mut mutation_warnings = Vec::new();
        // Source Vaults deleted because the target won a root_path collision:
        // their plan remaps are intentionally left without a destination (the
        // discard IS the plan), so the final probe must not score them as
        // unapplied.
        let mut discarded_vault_uids = std::collections::BTreeSet::new();

        // Complete all graph discovery before the first mutation.
        let project_merges = match self.plan_instance_project_merges(from, to) {
            Ok(plan) => plan,
            Err(error) => {
                return self.classify_merge_error(
                    from,
                    to,
                    expected_plan,
                    value,
                    confirmed_changed,
                    mutation_warnings,
                    "merge-preflight",
                    error,
                    faults.verify,
                );
            }
        };
        let all_vaults = match self.list_vaults(None) {
            Ok(vaults) => vaults,
            Err(error) => {
                return self.classify_merge_error(
                    from,
                    to,
                    expected_plan,
                    value,
                    confirmed_changed,
                    mutation_warnings,
                    "merge-preflight",
                    error,
                    faults.verify,
                );
            }
        };
        let mut source_vaults = all_vaults
            .iter()
            .filter(|vault| vault.instance_id == from)
            .cloned()
            .collect::<Vec<_>>();
        let target_vaults = all_vaults
            .into_iter()
            .filter(|vault| vault.instance_id == to)
            .map(|vault| (vault.root_path.clone(), vault))
            .collect::<std::collections::HashMap<_, _>>();
        let mut source_repos = match self.list_repos(Some(from)) {
            Ok(repos) => repos,
            Err(error) => {
                return self.classify_merge_error(
                    from,
                    to,
                    expected_plan,
                    value,
                    confirmed_changed,
                    mutation_warnings,
                    "merge-preflight",
                    error,
                    faults.verify,
                );
            }
        };
        source_vaults.sort_by(|left, right| left.uid.cmp(&right.uid));
        source_repos.sort_by(|left, right| left.uid.cmp(&right.uid));

        if faults.before_graph {
            return self.classify_merge_error(
                from,
                to,
                expected_plan,
                value,
                confirmed_changed,
                mutation_warnings,
                "merge-graph",
                StoreError::Query("injected failure before graph merge".to_string()),
                faults.verify,
            );
        }

        for vault in source_vaults {
            let root_path = vault.root_path.clone();
            let new_uid = vault_uid(to, &root_path);
            if let Some(target) = target_vaults.get(&root_path) {
                let source_count = match self.vault_note_count(&vault.uid) {
                    Ok(count) => count,
                    Err(error) => {
                        return self.classify_merge_error(
                            from,
                            to,
                            expected_plan,
                            value,
                            confirmed_changed,
                            mutation_warnings,
                            "merge-vault",
                            error,
                            faults.verify,
                        );
                    }
                };
                let target_count = match self.vault_note_count(&target.uid) {
                    Ok(count) => count,
                    Err(error) => {
                        return self.classify_merge_error(
                            from,
                            to,
                            expected_plan,
                            value,
                            confirmed_changed,
                            mutation_warnings,
                            "merge-vault",
                            error,
                            faults.verify,
                        );
                    }
                };
                if source_count > target_count {
                    let deletion =
                        match self.delete_vault_cascade_with_classified_outcome(&target.uid) {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                return self.classify_merge_error(
                                    from,
                                    to,
                                    expected_plan,
                                    value,
                                    confirmed_changed,
                                    mutation_warnings,
                                    "merge-vault",
                                    error,
                                    faults.verify,
                                );
                            }
                        };
                    mutation_warnings.extend(deletion.mutation_warnings);
                    if deletion.disposition == MutationDisposition::Ambiguous {
                        return Ok(MutationOutcome {
                            disposition: MutationDisposition::Ambiguous,
                            confirmed_changed: confirmed_changed || deletion.confirmed_changed,
                            value,
                            primary_failure: deletion.primary_failure,
                            mutation_warnings,
                        });
                    }
                    confirmed_changed |= deletion.confirmed_changed;
                    if let Err(error) = self.reparent_vault(&vault.uid, &new_uid, to) {
                        return self.classify_merge_error(
                            from,
                            to,
                            expected_plan,
                            value,
                            confirmed_changed,
                            mutation_warnings,
                            "merge-vault",
                            error,
                            faults.verify,
                        );
                    }
                    confirmed_changed = true;
                    if deletion.value.notes_deleted > 0 {
                        value.discarded.push(DiscardedVault {
                            root_path,
                            notes_discarded: deletion.value.notes_deleted,
                        });
                    }
                } else {
                    let deletion =
                        match self.delete_vault_cascade_with_classified_outcome(&vault.uid) {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                return self.classify_merge_error(
                                    from,
                                    to,
                                    expected_plan,
                                    value,
                                    confirmed_changed,
                                    mutation_warnings,
                                    "merge-vault",
                                    error,
                                    faults.verify,
                                );
                            }
                        };
                    mutation_warnings.extend(deletion.mutation_warnings);
                    if deletion.disposition == MutationDisposition::Ambiguous {
                        return Ok(MutationOutcome {
                            disposition: MutationDisposition::Ambiguous,
                            confirmed_changed: confirmed_changed || deletion.confirmed_changed,
                            value,
                            primary_failure: deletion.primary_failure,
                            mutation_warnings,
                        });
                    }
                    confirmed_changed |= deletion.confirmed_changed;
                    discarded_vault_uids.insert(vault.uid.clone());
                    if deletion.value.notes_deleted > 0 {
                        value.discarded.push(DiscardedVault {
                            root_path,
                            notes_discarded: deletion.value.notes_deleted,
                        });
                    }
                }
            } else if let Err(error) = self.reparent_vault(&vault.uid, &new_uid, to) {
                return self.classify_merge_error(
                    from,
                    to,
                    expected_plan,
                    value,
                    confirmed_changed,
                    mutation_warnings,
                    "merge-vault",
                    error,
                    faults.verify,
                );
            } else {
                confirmed_changed = true;
            }
            value.vaults += 1;
        }

        for repo in source_repos {
            let repo_ident = repo.name.clone().unwrap_or_else(|| repo.url.clone());
            let source_uid = repo.uid.clone();
            let target_uid = repo_uid(to, &repo.url);
            let deletion = match self.delete_repo_cascade_with_outcome(&source_uid) {
                Ok(outcome) => outcome,
                Err(error) => {
                    return self.classify_merge_error(
                        from,
                        to,
                        expected_plan,
                        value,
                        confirmed_changed,
                        mutation_warnings,
                        "merge-repo",
                        error,
                        faults.verify,
                    );
                }
            };
            mutation_warnings.extend(deletion.mutation_warnings);
            if matches!(
                deletion.disposition,
                MutationDisposition::CommittedPartial | MutationDisposition::Ambiguous
            ) {
                if deletion.disposition == MutationDisposition::Ambiguous {
                    return Ok(MutationOutcome {
                        disposition: MutationDisposition::Ambiguous,
                        confirmed_changed: confirmed_changed || deletion.confirmed_changed,
                        value,
                        primary_failure: deletion.primary_failure,
                        mutation_warnings,
                    });
                }
                let failure = deletion
                    .primary_failure
                    .unwrap_or_else(|| MutationFailure::new("merge-repo", "partial Repo deletion"));
                return self.classify_merge_error(
                    from,
                    to,
                    expected_plan,
                    value,
                    confirmed_changed || deletion.confirmed_changed,
                    mutation_warnings,
                    &failure.stage,
                    StoreError::Query(failure.message),
                    faults.verify,
                );
            }
            confirmed_changed |= deletion.confirmed_changed;
            let target_exists = match self.lookup_repo(&target_uid) {
                Ok(repo) => repo.is_some(),
                Err(error) => {
                    return self.classify_merge_error(
                        from,
                        to,
                        expected_plan,
                        value,
                        confirmed_changed,
                        mutation_warnings,
                        "merge-repo",
                        error,
                        faults.verify,
                    );
                }
            };
            if !target_exists {
                if let Err(error) = self.insert_repo(&Repo {
                    uid: target_uid,
                    instance_id: to.to_string(),
                    ..repo
                }) {
                    return self.classify_merge_error(
                        from,
                        to,
                        expected_plan,
                        value,
                        confirmed_changed,
                        mutation_warnings,
                        "merge-repo",
                        error,
                        faults.verify,
                    );
                }
                confirmed_changed = true;
            }
            value.repos += 1;
            value.repos_moved.push(repo_ident);
            value.repo_uids_removed.push(source_uid);
            if faults.after_repo == Some(value.repos) {
                let repos_merged = value.repos;
                return self.classify_merge_error(
                    from,
                    to,
                    expected_plan,
                    value,
                    confirmed_changed,
                    mutation_warnings,
                    "merge-repo",
                    StoreError::Query(format!(
                        "injected failure after merged Repo {}",
                        repos_merged
                    )),
                    faults.verify,
                );
            }
        }

        for project_merge in project_merges {
            if !project_merge.winner_preexists {
                if let Err(error) = self.insert_project(&project_merge.winner) {
                    return self.classify_merge_error(
                        from,
                        to,
                        expected_plan,
                        value,
                        confirmed_changed,
                        mutation_warnings,
                        "merge-project",
                        error,
                        faults.verify,
                    );
                }
                confirmed_changed = true;
            }
            for mapping in &project_merge.remaps {
                let deletion = match self.delete_project_cascade_classified(&mapping.source_uid) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        return self.classify_merge_error(
                            from,
                            to,
                            expected_plan,
                            value,
                            confirmed_changed,
                            mutation_warnings,
                            "merge-project",
                            error,
                            faults.verify,
                        );
                    }
                };
                mutation_warnings.extend(deletion.mutation_warnings);
                if deletion.disposition == MutationDisposition::Ambiguous {
                    return Ok(MutationOutcome {
                        disposition: MutationDisposition::Ambiguous,
                        confirmed_changed: confirmed_changed || deletion.confirmed_changed,
                        value,
                        primary_failure: deletion.primary_failure,
                        mutation_warnings,
                    });
                }
                confirmed_changed |= deletion.confirmed_changed;
            }
            value.projects += project_merge.source_count;
        }

        if faults.after_graph {
            return self.classify_merge_error(
                from,
                to,
                expected_plan,
                value,
                confirmed_changed,
                mutation_warnings,
                "merge-graph",
                StoreError::Query("injected failure after graph merge".to_string()),
                faults.verify,
            );
        }
        // Intentional collision discards satisfy their plan items by deleting
        // the source — the predicted destination is never created, so verify
        // the remaining plan only. An empty remainder means every planned
        // remap was an intentional discard: fully applied.
        let remaining_plan: Vec<InstanceUidRemap> = expected_plan
            .iter()
            .filter(|mapping| !discarded_vault_uids.contains(&mapping.source_uid))
            .cloned()
            .collect();
        let final_state = if remaining_plan.is_empty() {
            Ok(InstanceUidRemapPlanState::Applied)
        } else {
            self.verify_merge_plan(from, to, &remaining_plan, faults.verify)
        };
        match final_state {
            Ok(InstanceUidRemapPlanState::Applied) => {
                let mut mutation_warnings = mutation_warnings;
                self.converge_merged_instance_identity(from, to, &mut mutation_warnings);
                Ok(MutationOutcome {
                    disposition: MutationDisposition::CommittedComplete,
                    confirmed_changed,
                    value,
                    primary_failure: None,
                    mutation_warnings,
                })
            }
            Ok(state) => self.classify_merge_error(
                from,
                to,
                expected_plan,
                value,
                confirmed_changed,
                mutation_warnings,
                "merge-final-probe",
                StoreError::Query(format!(
                    "merge returned before exact plan reached Applied; state={state:?}"
                )),
                false,
            ),
            Err(error) => Ok(MutationOutcome {
                disposition: MutationDisposition::Ambiguous,
                confirmed_changed,
                value,
                primary_failure: Some(MutationFailure::new(
                    "merge-final-probe",
                    format!("exact merge plan verification failed: {error}"),
                )),
                mutation_warnings,
            }),
        }
    }

    /// nw-264. Converge the recorded identity on the surviving instance, at
    /// every point a merge reports its plan fully `Applied`.
    ///
    /// Called from THREE places rather than one because a merge can reach
    /// `Applied` three ways — an idempotent re-run of an already-applied plan,
    /// the normal final probe, and a stage error whose probe nonetheless finds
    /// the plan applied. A record that converged on only one of those routes
    /// would be a fork that reappears depending on how the merge finished,
    /// which is worse than one that never converges at all.
    ///
    /// A failure here is a WARNING, not a merge failure: the graph is already
    /// correctly reparented, and turning a successful merge into an error
    /// because a single Meta row would not move loses more than it protects.
    /// `rerecord_data_instance_id` refuses unless the graph already shows the
    /// merge complete, so the warning is the honest report of a record that is
    /// now stale.
    fn converge_merged_instance_identity(
        &self,
        from: &str,
        to: &str,
        mutation_warnings: &mut Vec<MutationFailure>,
    ) {
        match self.rerecord_data_instance_id(from, to) {
            Ok(true) => {
                tracing::info!(
                    from = %from,
                    to = %to,
                    "merge moved the recorded data instance id to the surviving instance"
                );
            }
            Ok(false) => {}
            Err(error) => mutation_warnings.push(MutationFailure::new(
                "merge-identity",
                format!(
                    "the graph was merged into {to:?} but the recorded data instance id \
                     could not be moved off {from:?} ({error}); a config-less `index` \
                     may re-adopt {from:?} and re-fork this graph"
                ),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_merge_error(
        &self,
        from: &str,
        to: &str,
        expected_plan: &[InstanceUidRemap],
        value: MergeResult,
        confirmed_changed: bool,
        mut mutation_warnings: Vec<MutationFailure>,
        stage: &str,
        primary: StoreError,
        verification_fault: bool,
    ) -> Result<MutationOutcome<MergeResult>, StoreError> {
        let state = match self.verify_merge_plan(from, to, expected_plan, verification_fault) {
            Ok(state) => state,
            Err(verification) => {
                return Ok(MutationOutcome {
                    disposition: MutationDisposition::Ambiguous,
                    confirmed_changed,
                    value,
                    primary_failure: Some(MutationFailure::new(
                        stage,
                        format!("{primary}; exact merge plan verification failed: {verification}"),
                    )),
                    mutation_warnings,
                });
            }
        };
        match state {
            InstanceUidRemapPlanState::Prepared if !confirmed_changed => Err(primary),
            InstanceUidRemapPlanState::Prepared | InstanceUidRemapPlanState::PartiallyApplied => {
                Ok(MutationOutcome {
                    disposition: MutationDisposition::CommittedPartial,
                    confirmed_changed: true,
                    value,
                    primary_failure: Some(MutationFailure::new(stage, primary)),
                    mutation_warnings,
                })
            }
            InstanceUidRemapPlanState::Applied => {
                mutation_warnings.push(MutationFailure::new(stage, primary));
                self.converge_merged_instance_identity(from, to, &mut mutation_warnings);
                Ok(MutationOutcome {
                    disposition: MutationDisposition::CommittedComplete,
                    confirmed_changed: true,
                    value,
                    primary_failure: None,
                    mutation_warnings,
                })
            }
        }
    }

    fn verify_merge_plan(
        &self,
        from: &str,
        to: &str,
        expected_plan: &[InstanceUidRemap],
        fault: bool,
    ) -> Result<InstanceUidRemapPlanState, StoreError> {
        if fault {
            Err(StoreError::Query(
                "injected exact merge plan verification failure".to_string(),
            ))
        } else {
            self.verify_instance_uid_remap_plan_state(from, to, expected_plan)
        }
    }

    // ── DB-level metadata ───────────────────────────────────────────────────

    /// Intentionally discard an unreadable semantic space so it can be rebuilt.
    ///
    /// This is the only supported escape hatch from fail-closed embedding
    /// identity degradation. It never adopts or guesses the malformed
    /// metadata: every vector artifact is durably removed first, then the
    /// authoritative Meta row is deleted in one transaction. If artifact
    /// retirement fails, the unreadable database identity remains in place and
    /// semantic reads/writes stay refused.
    pub fn reset_embedding_space_for_identity_repair(&self) -> Result<usize, StoreError> {
        // Sidecar retirement is an ordinary filesystem unlink and therefore
        // is not protected by lbug's read-only connection. Refuse on the
        // constructor-derived capability before touching any artifact; doing
        // this only when the metadata transaction begins would return a
        // read-only error after the durable vector index was already gone.
        if !self.is_read_write() {
            return Err(StoreError::Query(
                "embedding identity repair requires a read-write store; no artifacts were modified"
                    .to_string(),
            ));
        }
        let mut embedding_index = self
            .embedding_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut removed = embedding_index.len();

        if let Some(db_path) = self.db_path.as_ref() {
            for suffix in [".embeddings.journal", ".embeddings.bin", ".embeddings"] {
                let mut path = db_path.as_os_str().to_owned();
                path.push(suffix);
                let path = std::path::PathBuf::from(path);
                if suffix == ".embeddings.bin"
                    && let Ok(index) = crate::search::EmbeddingIndex::load_binary_v2(&path)
                {
                    removed = removed.max(index.len());
                }
                crate::durable_sidecar::remove_file_durable_if_exists(&path).map_err(|error| {
                    StoreError::Query(format!(
                        "retire embedding artifact {} during identity repair: {error}",
                        path.display()
                    ))
                })?;
            }
        }

        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION").map_err(|error| {
            StoreError::Query(format!("begin embedding identity reset: {error}"))
        })?;
        let result = (|| {
            exec_params(
                &conn,
                "MATCH (m:Meta {key: $k}) DETACH DELETE m",
                vec![("k", lbug::Value::String("embedding".to_string()))],
            )?;
            self.settle_commit(
                conn.query("COMMIT")
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
            )
            .map_err(|error| {
                StoreError::Query(format!("commit embedding identity reset: {error}"))
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = conn.query("ROLLBACK");
            return result.map(|()| removed);
        }

        embedding_index.clear();
        embedding_index.set_recorded_model_id(None);
        embedding_index.set_recorded_pipeline_fingerprint(None);
        embedding_index.set_similarity(nestweaver_schema::EmbeddingSimilarity::Cosine);
        embedding_index.reset_force_guard();
        self.clear_embedding_identity_error();
        Ok(removed)
    }

    /// Persist the embedding model ID and vector dimension as a singleton
    /// `Meta` node in the database. lbug does not support MERGE or SET, so
    /// we use the established delete-then-create upsert pattern. The node
    /// is keyed by the fixed string `"embedding"` — only one such record
    /// can exist at a time. Calling this again replaces any previous value.
    pub fn set_embedding_metadata(&self, model_id: &str, dimension: u32) -> Result<(), StoreError> {
        let pipeline = nestweaver_schema::EmbeddingPipelineV2::external(
            "legacy-unverified",
            model_id,
            dimension,
        );
        self.set_embedding_pipeline(&pipeline)
    }

    /// Persist the complete embedding-pipeline contract as the authoritative
    /// singleton and synchronize the in-memory write guard to its fingerprint.
    pub fn set_embedding_pipeline(
        &self,
        pipeline: &nestweaver_schema::EmbeddingPipelineV2,
    ) -> Result<(), StoreError> {
        pipeline
            .validate()
            .map_err(|error| StoreError::Query(format!("invalid embedding pipeline: {error}")))?;
        let fingerprint = pipeline.fingerprint().map_err(|error| {
            StoreError::Query(format!("fingerprint embedding pipeline: {error}"))
        })?;
        let mut embedding_index = self
            .embedding_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let conn = self.conn()?;
        let value = serde_json::to_string(pipeline)
            .map_err(|error| StoreError::Query(format!("serialize embedding pipeline: {error}")))?;
        conn.query("BEGIN TRANSACTION").map_err(|error| {
            StoreError::Query(format!("begin embedding pipeline update: {error}"))
        })?;
        let result = (|| {
            exec_params(
                &conn,
                "MATCH (m:Meta {key: $k}) DETACH DELETE m",
                vec![("k", lbug::Value::String("embedding".to_string()))],
            )?;
            exec_params(
                &conn,
                "CREATE (:Meta {key: $k, value: $v})",
                vec![
                    ("k", lbug::Value::String("embedding".to_string())),
                    ("v", lbug::Value::String(value)),
                ],
            )?;
            self.settle_commit(
                conn.query("COMMIT")
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
            )
            .map_err(|error| {
                StoreError::Query(format!("commit embedding pipeline update: {error}"))
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = conn.query("ROLLBACK");
        }
        if result.is_ok() {
            embedding_index.set_recorded_pipeline_fingerprint(Some(fingerprint));
            embedding_index.set_recorded_pipeline(Some(pipeline.clone()));
            embedding_index.set_recorded_model_id(Some(pipeline.model_id.clone()));
            embedding_index.set_similarity(pipeline.similarity.clone());
            self.clear_embedding_identity_error();
        }
        result
    }

    /// Record the eligibility policy after the repository's graph has been
    /// rebuilt and before its publication marker is cleared. Callers retain
    /// their normal mutation/publication authority for this operation.
    pub fn set_repo_index_policy(
        &self,
        repo_uid: &str,
        fingerprint: &str,
    ) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let result = Self::set_repo_index_policy_on(&conn, repo_uid, fingerprint)
            .and_then(|()| self.commit_transaction(&conn));
        if result.is_err() {
            let _ = conn.query("ROLLBACK");
        }
        result
    }

    /// Update policy metadata in the caller's existing graph transaction.
    /// This function never commits: graph changes and their policy proof must
    /// become visible together, or both roll back.
    pub fn set_repo_index_policy_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        fingerprint: &str,
    ) -> Result<(), StoreError> {
        if fingerprint.is_empty() {
            return Err(StoreError::Query(
                "repo index policy must not be empty".into(),
            ));
        }
        let key = format!("repo-index-policy:{repo_uid}");
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![("k", lbug::Value::String(key.clone()))],
        )?;
        exec_params(
            conn,
            "CREATE (:Meta {key: $k, value: $v})",
            vec![
                ("k", lbug::Value::String(key)),
                ("v", lbug::Value::String(fingerprint.to_string())),
            ],
        )
    }

    /// Replace or clear directory provenance within the source publication transaction.
    pub fn set_repo_directory_provenance_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        proof: Option<&str>,
    ) -> Result<(), StoreError> {
        let key = format!("repo-directory-provenance-v1:{repo_uid}");
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![("k", lbug::Value::String(key.clone()))],
        )?;
        if let Some(proof) = proof {
            if proof.is_empty() {
                return Err(StoreError::Query("empty directory provenance".into()));
            }
            exec_params(
                conn,
                "CREATE (:Meta {key: $k, value: $v})",
                vec![
                    ("k", lbug::Value::String(key)),
                    ("v", lbug::Value::String(proof.to_owned())),
                ],
            )?;
        }
        Ok(())
    }

    /// Record the shared Git exclusion policy covered by this publication.
    fn set_repo_shared_git_exclude_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        proof: &str,
    ) -> Result<(), StoreError> {
        let key = format!("repo-shared-git-exclude-v1:{repo_uid}");
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![("k", lbug::Value::String(key.clone()))],
        )?;
        exec_params(
            conn,
            "CREATE (:Meta {key: $k, value: $v})",
            vec![
                ("k", lbug::Value::String(key)),
                ("v", lbug::Value::String(proof.to_owned())),
            ],
        )
    }

    /// Publish the resolver input proof with the edges it describes.
    pub fn set_repo_resolver_inputs_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        proof: &str,
    ) -> Result<(), StoreError> {
        Self::clear_repo_resolver_inputs_on(conn, repo_uid)?;
        exec_params(
            conn,
            "CREATE (:Meta {key: $k, value: $v})",
            vec![
                (
                    "k",
                    lbug::Value::String(format!("{REPO_RESOLVER_INPUTS_PREFIX}{repo_uid}")),
                ),
                ("v", lbug::Value::String(proof.to_owned())),
            ],
        )
    }

    /// Invalidate a proof before committing edges that it cannot attest.
    pub fn clear_repo_resolver_inputs_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![(
                "k",
                lbug::Value::String(format!("{REPO_RESOLVER_INPUTS_PREFIX}{repo_uid}")),
            )],
        )
    }

    /// Record, in its own committed transaction, that a publication of
    /// `repo_uid` has started and may be left partial. See
    /// [`REPO_PUBLICATION_INCOMPLETE_PREFIX`].
    pub fn set_repo_publication_incomplete(
        &self,
        repo_uid: &str,
        reason: &str,
    ) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        let result = Self::set_repo_publication_incomplete_on(&conn, repo_uid, reason)
            .and_then(|()| self.commit_transaction(&conn));
        if result.is_err() {
            let _ = conn.query("ROLLBACK");
        }
        result
    }

    /// Record publication debt on the same transaction as its first graph write.
    pub fn set_repo_publication_incomplete_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        reason: &str,
    ) -> Result<(), StoreError> {
        Self::clear_repo_publication_incomplete_on(conn, repo_uid)?;
        exec_params(
            conn,
            "CREATE (:Meta {key: $k, value: $v})",
            vec![
                (
                    "k",
                    lbug::Value::String(format!("{REPO_PUBLICATION_INCOMPLETE_PREFIX}{repo_uid}")),
                ),
                ("v", lbug::Value::String(reason.to_string())),
            ],
        )?;
        Self::clear_repo_resolver_inputs_on(conn, repo_uid)
    }

    /// Retire the publication-incomplete debt for `repo_uid` after a
    /// publication that rewrote the whole repo graph has fully landed.
    pub fn clear_repo_publication_incomplete(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::clear_repo_publication_incomplete_on(&conn, repo_uid)
    }

    /// Complete a multi-transaction source publication with its resolver proof.
    pub fn finish_repo_source_publication(
        &self,
        repo_uid: &str,
        proof: &str,
    ) -> Result<(), StoreError> {
        self.finish_repo_source_publication_with_shared_git_exclude(repo_uid, Some(proof), None)
    }

    /// Commit the evidence for the source inventory and resolver edges before
    /// clearing debt, including full replacements and zero-file index runs.
    pub fn finish_repo_source_publication_with_shared_git_exclude(
        &self,
        repo_uid: &str,
        resolver_proof: Option<&str>,
        shared_git_exclude: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.begin_transaction()?;
        if let Some(proof) = resolver_proof {
            Self::set_repo_resolver_inputs_on(&conn, repo_uid, proof)?;
        }
        if let Some(proof) = shared_git_exclude {
            Self::set_repo_shared_git_exclude_on(&conn, repo_uid, proof)?;
        }
        Self::clear_repo_publication_incomplete_on(&conn, repo_uid)?;
        self.commit_transaction(&conn)
    }

    fn clear_repo_publication_incomplete_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![(
                "k",
                lbug::Value::String(format!("{REPO_PUBLICATION_INCOMPLETE_PREFIX}{repo_uid}")),
            )],
        )
    }

    /// Record that contract derivation failed for `repo_uid`.
    ///
    /// Contract derivation is best-effort: a malformed spec or a rejected bulk
    /// insert leaves the repo with its PREVIOUS contracts (or none at all)
    /// while indexing still succeeds. Nothing in the resulting graph
    /// distinguishes "this repo declares no contracts" from "this repo's
    /// contracts could not be derived", so the failure is persisted here as a
    /// `Meta` marker keyed
    /// [`CONTRACT_DERIVATION_FAILED_PREFIX`]`<repo_uid>` and read back at query
    /// time by the drift analysis.
    ///
    /// `reason` is stored for operators reading the DB directly; the query-time
    /// surfaces report only WHICH repos are degraded, never the error text.
    pub fn set_contract_derivation_failed(
        &self,
        repo_uid: &str,
        reason: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let key = format!("{CONTRACT_DERIVATION_FAILED_PREFIX}{repo_uid}");

        // Delete-then-create upsert (lbug has no MERGE/SET), matching
        // `set_embedding_metadata`. Best-effort delete: an old DB may have no
        // Meta table at all.
        let _ = exec_params(
            &conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![("k", lbug::Value::String(key.clone()))],
        );

        exec_params(
            &conn,
            "CREATE (:Meta {key: $k, value: $v})",
            vec![
                ("k", lbug::Value::String(key)),
                ("v", lbug::Value::String(reason.to_string())),
            ],
        )
    }

    /// Clear the contract-derivation failure marker for `repo_uid`.
    ///
    /// Called on every successful derivation so a repo heals as soon as it is
    /// re-indexed cleanly. Best-effort by design — a DB with no `Meta` table
    /// has no marker to clear.
    pub fn clear_contract_derivation_failed(&self, repo_uid: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        Self::clear_contract_derivation_failed_on(&conn, repo_uid)
    }

    /// Clear a repository's failure marker on the caller's transaction.
    pub fn clear_contract_derivation_failed_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![(
                "k",
                lbug::Value::String(format!("{CONTRACT_DERIVATION_FAILED_PREFIX}{repo_uid}")),
            )],
        )
    }

    /// Upgrade the derived Contract graph from global v1 UIDs to repository-
    /// scoped v2 UIDs inside the caller's publication transaction.
    ///
    /// Contract rows are wholly derived. The first v2 publisher therefore
    /// removes every legacy row, marks every indexed repo as owing a v2
    /// derivation, and records the generation atomically. The current repo's
    /// debt is cleared only after its scoped rows and edges have landed.
    pub fn ensure_contract_derivation_v2_on(
        conn: &crate::db::StoreConnection<'_>,
    ) -> Result<(), StoreError> {
        let generation = {
            let mut stmt = conn
                .prepare("MATCH (m:Meta {key: $k}) RETURN m.value")
                .map_err(|e| StoreError::Query(format!("prepare contract generation: {e}")))?;
            let mut rows = conn
                .execute(
                    &mut stmt,
                    vec![(
                        "k",
                        lbug::Value::String(CONTRACT_DERIVATION_GENERATION_KEY.to_string()),
                    )],
                )
                .map_err(|e| StoreError::Query(format!("read contract generation: {e}")))?;
            rows.next()
                .and_then(|row| crate::read::extract_string(&row, 0).ok())
        };
        if generation.as_deref() == Some(CONTRACT_DERIVATION_GENERATION) {
            return Ok(());
        }

        let repo_uids: Vec<String> = conn
            .query("MATCH (r:Repo) RETURN r.uid")
            .map_err(|e| StoreError::Query(format!("list repos for contract migration: {e}")))?
            .filter_map(|row| crate::read::extract_string(&row, 0).ok())
            .collect();

        conn.query("MATCH (c:Contract) DETACH DELETE c")
            .map_err(|e| StoreError::Query(format!("purge legacy contracts: {e}")))?;

        for repo_uid in repo_uids {
            let key = format!("{CONTRACT_DERIVATION_DEBT_PREFIX}{repo_uid}");
            let _ = exec_params(
                conn,
                "MATCH (m:Meta {key: $k}) DETACH DELETE m",
                vec![("k", lbug::Value::String(key.clone()))],
            );
            exec_params(
                conn,
                "CREATE (:Meta {key: $k, value: $v})",
                vec![
                    ("k", lbug::Value::String(key)),
                    (
                        "v",
                        lbug::Value::String(CONTRACT_DERIVATION_GENERATION.to_string()),
                    ),
                ],
            )?;
        }

        let _ = exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![(
                "k",
                lbug::Value::String(CONTRACT_DERIVATION_GENERATION_KEY.to_string()),
            )],
        );
        exec_params(
            conn,
            "CREATE (:Meta {key: $k, value: $v})",
            vec![
                (
                    "k",
                    lbug::Value::String(CONTRACT_DERIVATION_GENERATION_KEY.to_string()),
                ),
                (
                    "v",
                    lbug::Value::String(CONTRACT_DERIVATION_GENERATION.to_string()),
                ),
            ],
        )
    }

    /// Clear one repository's migration debt on the caller's transaction.
    pub fn clear_contract_derivation_debt_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<(), StoreError> {
        exec_params(
            conn,
            "MATCH (m:Meta {key: $k}) DETACH DELETE m",
            vec![(
                "k",
                lbug::Value::String(format!("{CONTRACT_DERIVATION_DEBT_PREFIX}{repo_uid}")),
            )],
        )
    }
}

#[cfg(test)]
mod embedding_write_identity_tests {
    use super::*;

    #[test]
    fn direct_embedding_updates_propagate_unreadable_identity() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("embedding-write-identity.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        store.set_embedding_metadata("verified-model", 2).unwrap();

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
        for error in [
            degraded
                .update_note_embedding("note:rejected", &[1.0, 0.0])
                .unwrap_err(),
            degraded
                .update_heading_embedding("heading:rejected", &[1.0, 0.0])
                .unwrap_err(),
            degraded
                .update_symbol_embedding("symbol:rejected", &[1.0, 0.0])
                .unwrap_err(),
        ] {
            assert!(
                matches!(error, StoreError::EmbeddingIdentityUnreadable { .. }),
                "direct embedding update returned the wrong error: {error}"
            );
        }
    }
}

#[cfg(test)]
mod copy_from_tests {
    use super::*;
    use std::io::Write as IoWrite;

    /// Verify that lbug 0.16 supports COPY FROM CSV for NODE tables (Symbol).
    ///
    /// Column order must match the CREATE NODE TABLE definition exactly:
    /// uid, name, kind, repo_uid, file_path, start_line, end_line,
    /// signature, summary, content_hash, pagerank_score, is_entry_point,
    /// entry_point_kind, framework_hint
    ///
    /// This test MUST pass — if COPY FROM CSV does not work for node tables
    /// the bulk-CSV indexing optimization cannot proceed.
    #[test]
    fn test_copy_from_csv_node_table() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_copy_node.lbug");
        let store = GraphStore::create(&db_path).unwrap();

        // Write a CSV with a header row + 100 Symbol rows.
        // Column order matches CREATE NODE TABLE Symbol(...) exactly.
        let csv_path = dir.path().join("symbols.csv");
        {
            let mut f = std::fs::File::create(&csv_path).unwrap();
            // Header — COPY FROM with HEADER=true should skip this line.
            writeln!(
                f,
                "uid,name,kind,repo_uid,file_path,start_line,end_line,\
                 signature,summary,content_hash,pagerank_score,is_entry_point,\
                 entry_point_kind,framework_hint,canonical_id,visibility"
            )
            .unwrap();
            for i in 0..100 {
                writeln!(
                    f,
                    "sym:{i},sym_name_{i},function,repo:test,src/lib.rs,{i},{i},\
                     \"fn sym_{i}()\",\"summary {i}\",hash{i:04},0.0,false,,,,",
                )
                .unwrap();
            }
        }

        let csv_str = csv_path.to_str().unwrap();

        // Try COPY FROM with HEADER=true first (Kùzu-standard syntax).
        let result_with_header = {
            let conn = store.conn().unwrap();
            conn.query(&format!("COPY Symbol FROM '{csv_str}' (HEADER=true)"))
                .map(|rows| rows.to_string())
        };

        let count_after = {
            let conn = store.conn().unwrap();
            let rows = conn
                .query("MATCH (s:Symbol) RETURN count(s)")
                .expect("count query failed");
            rows.filter_map(|row| {
                row.first().and_then(|v| match v {
                    lbug::Value::Int64(n) => Some(*n),
                    _ => None,
                })
            })
            .next()
            .unwrap_or(0)
        };

        if result_with_header.is_ok() && count_after == 100 {
            // success
        } else {
            // Try without HEADER option — lbug may treat the first row as data.
            // First clear any partial inserts.
            {
                let conn = store.conn().unwrap();
                let _ = conn.query("MATCH (s:Symbol) DETACH DELETE s");
            }

            // Rewrite CSV without header row.
            let csv_no_hdr_path = dir.path().join("symbols_no_header.csv");
            {
                let mut f = std::fs::File::create(&csv_no_hdr_path).unwrap();
                for i in 0..100 {
                    writeln!(
                        f,
                        "sym:{i},sym_name_{i},function,repo:test,src/lib.rs,{i},{i},\
                         \"fn sym_{i}()\",\"summary {i}\",hash{i:04},0.0,false,,,,",
                    )
                    .unwrap();
                }
            }

            let csv_no_hdr_str = csv_no_hdr_path.to_str().unwrap();
            let result_no_header = {
                let conn = store.conn().unwrap();
                conn.query(&format!("COPY Symbol FROM '{csv_no_hdr_str}'"))
                    .map(|rows| rows.to_string())
            };

            let count_no_hdr = {
                let conn = store.conn().unwrap();
                let rows = conn
                    .query("MATCH (s:Symbol) RETURN count(s)")
                    .expect("count query failed");
                rows.filter_map(|row| {
                    row.first().and_then(|v| match v {
                        lbug::Value::Int64(n) => Some(*n),
                        _ => None,
                    })
                })
                .next()
                .unwrap_or(0)
            };

            if result_no_header.is_ok() && count_no_hdr == 100 {
                // success
            } else {
                panic!(
                    "FAIL: COPY FROM CSV did not insert 100 symbols. \
                     with_header_result={result_with_header:?}, count={count_after}; \
                     no_header_result={result_no_header:?}, count={count_no_hdr}"
                );
            }
        }
    }

    /// Exploratory: verify whether lbug 0.16 supports COPY FROM CSV for REL
    /// (relationship/edge) tables. REPO_HAS_FILE has no properties so the CSV
    /// only needs (from_uid, to_uid) — the primary keys of Repo and File.
    ///
    /// If COPY FROM works: asserts the edges were created.
    /// If COPY FROM fails: prints the error and documents the limitation —
    /// does NOT panic, because this test is purely exploratory.
    #[test]
    fn test_copy_from_csv_rel_table() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_copy_rel.lbug");
        let store = GraphStore::create(&db_path).unwrap();

        // Insert prerequisite Repo and File nodes via normal Cypher.
        {
            let conn = store.conn().unwrap();
            conn.query(
                "CREATE (:Repo {uid: 'repo:test', url: 'https://example.com', \
                 indexed_sha: 'abc', staleness_commits_behind: 0, \
                 instance_id: 'inst:test', name: 'testrepo'})",
            )
            .expect("insert Repo");

            for i in 0..10 {
                conn.query(&format!(
                    "CREATE (:File {{uid: 'file:{i}', path: 'src/file{i}.rs', \
                     repo_uid: 'repo:test', content_hash: 'hash{i}'}})"
                ))
                .expect("insert File");
            }
        }

        // Write a CSV with (repo_uid, file_uid) pairs for REPO_HAS_FILE.
        // Kùzu REL table COPY FROM expects (from_pk, to_pk) in column order.
        let csv_path = dir.path().join("repo_has_file.csv");
        {
            let mut f = std::fs::File::create(&csv_path).unwrap();
            for i in 0..10 {
                writeln!(f, "repo:test,file:{i}").unwrap();
            }
        }

        let csv_str = csv_path.to_str().unwrap();

        // Consumed inside the block: a result may not outlive the
        // connection that produced it.
        let result = {
            let conn = store.conn().unwrap();
            conn.query(&format!("COPY REPO_HAS_FILE FROM '{csv_str}'"))
                .map(|_| ())
        };

        match result {
            Ok(_) => {
                // Verify the edges landed.
                let conn = store.conn().unwrap();
                let rows = conn
                    .query("MATCH (r:Repo)-[:REPO_HAS_FILE]->(f:File) RETURN count(r)")
                    .expect("count edges");
                let edge_count: i64 = rows
                    .filter_map(|row| {
                        row.first().and_then(|v| match v {
                            lbug::Value::Int64(n) => Some(*n),
                            _ => None,
                        })
                    })
                    .next()
                    .unwrap_or(0);

                assert_eq!(
                    edge_count, 10,
                    "expected 10 REPO_HAS_FILE edges after COPY FROM CSV"
                );
            }
            Err(e) => {
                // Document the failure — do not panic. The optimization path
                // for edge tables will need a different approach (e.g. batch
                // Cypher MATCH+CREATE).
                eprintln!(
                    "INFO: COPY FROM CSV for REL table (REPO_HAS_FILE) is NOT supported \
                     in this lbug build. Error: {e}"
                );
                eprintln!("Edge COPY FROM will need a batch Cypher workaround.");
            }
        }
    }

    // ── CSV dialect pinning (COPY_CSV_OPTS) ────────────────────────────────
    //
    // lbug's CSV dialect detector samples only the first 256 rows. We write
    // with `QuoteStyle::Necessary`, so if no sampled row happens to contain a
    // comma, a quote, or a newline, the detector concludes the file never
    // quotes and disables the quote character outright — and every later
    // quoted field is then split on its embedded commas, shifting the row.
    //
    // Every fixture below is therefore shaped deliberately: at least 256
    // completely plain rows, then one awkward row. `assert_fixture_shape`
    // enforces that shape, because a fixture with the awkward row near the
    // top passes on the unpinned build and proves nothing.

    /// Rows lbug's CSV dialect detector samples before deciding the dialect.
    pub(super) const DIALECT_SAMPLE_ROWS: usize = 256;

    /// A field value that needs quoting: it carries both an embedded delimiter
    /// (exercises `DELIM`/`QUOTE`) and an embedded quote (exercises `ESCAPE`,
    /// which the `csv` crate emits by doubling, not by backslash).
    const AWKWARD: &str = "handles \"a, b\" and c, d";

    /// Assert a generated CSV really can reproduce the auto-detect bug: no row
    /// inside the detector's sample window may need quoting, and the first row
    /// after it must.
    pub(super) fn assert_fixture_shape(csv_path: &Path) {
        let text = std::fs::read_to_string(csv_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.len() > DIALECT_SAMPLE_ROWS,
            "fixture has {} rows; it must exceed the {DIALECT_SAMPLE_ROWS}-row sample window",
            lines.len()
        );
        for (i, line) in lines.iter().take(DIALECT_SAMPLE_ROWS).enumerate() {
            assert!(
                !line.contains('"'),
                "sampled row {i} is quoted, so the detector would keep the quote \
                 character and the fixture could not reproduce the bug: {line}"
            );
        }
        assert!(
            lines[DIALECT_SAMPLE_ROWS].contains('"'),
            "the row after the sample window must need quoting: {}",
            lines[DIALECT_SAMPLE_ROWS]
        );
    }

    fn string_col(row: &[lbug::Value], idx: usize) -> String {
        match row.get(idx) {
            Some(lbug::Value::String(s)) => s.clone(),
            other => panic!("expected String at column {idx}, got {other:?}"),
        }
    }

    /// Collect `RETURN <string>, <string>` rows into a lookup keyed by column 0.
    fn string_pairs(store: &GraphStore, query: &str) -> std::collections::HashMap<String, String> {
        let conn = store.conn().unwrap();
        conn.query(query)
            .expect("read-back query failed")
            .map(|row| (string_col(&row, 0), string_col(&row, 1)))
            .collect()
    }

    pub(super) fn plain_symbol(i: usize) -> Symbol {
        Symbol {
            uid: format!("sym:plain:{i:04}"),
            name: format!("plain_{i:04}"),
            kind: nestweaver_schema::SymbolKind::Function,
            repo_uid: "repo:dialect".to_string(),
            file_path: "src/lib.rs".to_string(),
            start_line: i as u32,
            end_line: i as u32,
            signature: format!("fn plain_{i:04}()"),
            summary: Some(format!("summary {i:04}")),
            content_hash: format!("hash{i:04}"),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: nestweaver_schema::Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    fn plain_file(i: usize) -> File {
        File {
            uid: format!("file:plain:{i:04}"),
            path: format!("src/plain_{i:04}.rs"),
            repo_uid: "repo:dialect".to_string(),
            content_hash: format!("hash{i:04}"),
        }
    }

    fn plain_service(i: usize) -> Service {
        Service {
            uid: format!("svc:plain:{i:04}"),
            name: format!("plain_{i:04}"),
            repo_uid: "repo:dialect".to_string(),
            summary: Some(format!("summary {i:04}")),
            summary_hash: Some(format!("hash{i:04}")),
            embedding: None,
        }
    }

    fn plain_contract(i: usize) -> Contract {
        Contract {
            uid: format!("ct:plain:{i:04}"),
            kind: "http".to_string(),
            verb: Some("GET".to_string()),
            path: Some(format!("/plain/{i:04}")),
            operation_id: Some(format!("plain_{i:04}")),
            repo_uid: "repo:dialect".to_string(),
            source_path: format!("src/plain_{i:04}.rs"),
            confidence: 1.0,
        }
    }

    /// COPY Symbol: `signature` and `summary` routinely carry commas, and this
    /// is the highest-volume COPY path in the store.
    #[test]
    fn copy_symbol_keeps_comma_bearing_fields_after_the_dialect_sample() {
        let store = GraphStore::in_memory().unwrap();

        let mut symbols: Vec<Symbol> = (0..DIALECT_SAMPLE_ROWS).map(plain_symbol).collect();
        let mut awkward = plain_symbol(DIALECT_SAMPLE_ROWS);
        awkward.signature = format!("fn awkward(a: u32, b: &str) -> {AWKWARD}");
        awkward.summary = Some(AWKWARD.to_string());
        symbols.push(awkward.clone());

        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("symbols.csv");
        write_symbols_csv(&symbols, &csv_path).unwrap();
        assert_fixture_shape(&csv_path);

        store.batch_insert_symbols(&symbols).unwrap();

        let signatures = string_pairs(&store, "MATCH (s:Symbol) RETURN s.uid, s.signature");
        let summaries = string_pairs(&store, "MATCH (s:Symbol) RETURN s.uid, s.summary");
        assert_eq!(signatures.len(), symbols.len(), "row count changed");
        assert_eq!(
            signatures.get(&awkward.uid),
            Some(&awkward.signature),
            "COPY Symbol shifted columns on a quoted signature"
        );
        assert_eq!(
            summaries.get(&awkward.uid),
            awkward.summary.as_ref(),
            "COPY Symbol shifted columns on a quoted summary"
        );
    }

    /// COPY File: a repository may legitimately contain a comma in a path.
    #[test]
    fn copy_file_keeps_comma_bearing_paths_after_the_dialect_sample() {
        let store = GraphStore::in_memory().unwrap();

        let mut files: Vec<File> = (0..DIALECT_SAMPLE_ROWS).map(plain_file).collect();
        let mut awkward = plain_file(DIALECT_SAMPLE_ROWS);
        awkward.path = format!("src/{AWKWARD}.rs");
        files.push(awkward.clone());

        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("files.csv");
        write_files_csv(&files, &csv_path).unwrap();
        assert_fixture_shape(&csv_path);

        store.batch_insert_files(&files).unwrap();

        let paths = string_pairs(&store, "MATCH (f:File) RETURN f.uid, f.path");
        assert_eq!(paths.len(), files.len(), "row count changed");
        assert_eq!(
            paths.get(&awkward.uid),
            Some(&awkward.path),
            "COPY File shifted columns on a quoted path"
        );
    }

    /// COPY Service, reached through `bulk_index_write`'s inlined COPY.
    #[test]
    fn copy_service_keeps_comma_bearing_summaries_after_the_dialect_sample() {
        let store = GraphStore::in_memory().unwrap();

        let mut services: Vec<Service> = (0..DIALECT_SAMPLE_ROWS).map(plain_service).collect();
        let mut awkward = plain_service(DIALECT_SAMPLE_ROWS);
        awkward.summary = Some(AWKWARD.to_string());
        services.push(awkward.clone());

        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("services.csv");
        write_services_csv(&services, &csv_path).unwrap();
        assert_fixture_shape(&csv_path);

        store
            .bulk_index_write(&[], &[], &[], &[], &services, &[])
            .unwrap();

        let summaries = string_pairs(&store, "MATCH (s:Service) RETURN s.uid, s.summary");
        let hashes = string_pairs(&store, "MATCH (s:Service) RETURN s.uid, s.summary_hash");
        assert_eq!(summaries.len(), services.len(), "row count changed");
        assert_eq!(
            summaries.get(&awkward.uid),
            awkward.summary.as_ref(),
            "COPY Service shifted columns on a quoted summary"
        );
        assert_eq!(
            hashes.get(&awkward.uid),
            awkward.summary_hash.as_ref(),
            "COPY Service shifted the column after a quoted summary"
        );
    }

    /// COPY Contract: the observed production corruption put a repo UID in the
    /// FLOAT `confidence` column when a quoted route path shifted the row.
    #[test]
    fn copy_contract_keeps_comma_bearing_paths_after_the_dialect_sample() {
        let store = GraphStore::in_memory().unwrap();

        let mut contracts: Vec<Contract> = (0..DIALECT_SAMPLE_ROWS).map(plain_contract).collect();
        let mut awkward = plain_contract(DIALECT_SAMPLE_ROWS);
        awkward.path = Some(format!("/awkward/{AWKWARD}"));
        awkward.operation_id = Some(AWKWARD.to_string());
        contracts.push(awkward.clone());

        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("contracts.csv");
        write_contracts_csv(&contracts, &csv_path).unwrap();
        assert_fixture_shape(&csv_path);

        store.batch_insert_contracts(&contracts).unwrap();

        let stored = store.list_contracts(None).unwrap();
        assert_eq!(stored.len(), contracts.len(), "row count changed");
        let got = stored
            .iter()
            .find(|c| c.uid == awkward.uid)
            .expect("awkward contract missing");
        assert_eq!(got.path, awkward.path, "quoted route path was split");
        assert_eq!(
            got.operation_id, awkward.operation_id,
            "quoted operation_id was split"
        );
        assert_eq!(
            got.repo_uid, awkward.repo_uid,
            "a shifted row would push the repo UID out of its column"
        );
        assert_eq!(
            got.confidence, awkward.confidence,
            "a shifted row lands a string in the FLOAT confidence column"
        );
        assert_eq!(
            got.source_path, awkward.source_path,
            "source_path shifted after the quoted fields"
        );
    }

    /// COPY FILE_HAS_SYMBOL: both edge columns are primary keys, so a split
    /// quoted UID either shifts the row or fails the copy outright.
    #[test]
    fn copy_file_symbol_edges_keep_comma_bearing_uids_after_the_dialect_sample() {
        let store = GraphStore::in_memory().unwrap();

        let awkward_file_uid = format!("file:{AWKWARD}");
        let awkward_symbol_uid = format!("sym:{AWKWARD}");

        // Seed endpoints through the parameterized (non-COPY) inserts so the
        // edge COPY is the only path under test.
        for i in 0..DIALECT_SAMPLE_ROWS {
            store.insert_file(&plain_file(i)).unwrap();
            store.insert_symbol(&plain_symbol(i)).unwrap();
        }
        let mut awkward_file = plain_file(DIALECT_SAMPLE_ROWS);
        awkward_file.uid = awkward_file_uid.clone();
        store.insert_file(&awkward_file).unwrap();
        let mut awkward_symbol = plain_symbol(DIALECT_SAMPLE_ROWS);
        awkward_symbol.uid = awkward_symbol_uid.clone();
        store.insert_symbol(&awkward_symbol).unwrap();

        let plain_uids: Vec<(String, String)> = (0..DIALECT_SAMPLE_ROWS)
            .map(|i| (plain_file(i).uid, plain_symbol(i).uid))
            .collect();
        let mut edges: Vec<(&str, &str)> = plain_uids
            .iter()
            .map(|(f, s)| (f.as_str(), s.as_str()))
            .collect();
        edges.push((awkward_file_uid.as_str(), awkward_symbol_uid.as_str()));

        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("file_has_symbol.csv");
        write_edge_pair_csv(&edges, &csv_path).unwrap();
        assert_fixture_shape(&csv_path);

        store.batch_insert_file_symbol_edges(&edges).unwrap();

        let linked = string_pairs(
            &store,
            "MATCH (f:File)-[:FILE_HAS_SYMBOL]->(s:Symbol) RETURN f.uid, s.uid",
        );
        assert_eq!(linked.len(), edges.len(), "edge count changed");
        assert_eq!(
            linked.get(&awkward_file_uid),
            Some(&awkward_symbol_uid),
            "COPY FILE_HAS_SYMBOL split a quoted UID"
        );
    }

    /// COPY SERVICE_HAS_SYMBOL: same edge-pair CSV writer, different table.
    #[test]
    fn copy_service_symbol_edges_keep_comma_bearing_uids_after_the_dialect_sample() {
        let store = GraphStore::in_memory().unwrap();

        let awkward_service_uid = format!("svc:{AWKWARD}");
        let awkward_symbol_uid = format!("sym:{AWKWARD}");

        for i in 0..DIALECT_SAMPLE_ROWS {
            store.insert_service(&plain_service(i)).unwrap();
            store.insert_symbol(&plain_symbol(i)).unwrap();
        }
        let mut awkward_service = plain_service(DIALECT_SAMPLE_ROWS);
        awkward_service.uid = awkward_service_uid.clone();
        store.insert_service(&awkward_service).unwrap();
        let mut awkward_symbol = plain_symbol(DIALECT_SAMPLE_ROWS);
        awkward_symbol.uid = awkward_symbol_uid.clone();
        store.insert_symbol(&awkward_symbol).unwrap();

        let plain_uids: Vec<(String, String)> = (0..DIALECT_SAMPLE_ROWS)
            .map(|i| (plain_service(i).uid, plain_symbol(i).uid))
            .collect();
        let mut edges: Vec<(&str, &str)> = plain_uids
            .iter()
            .map(|(svc, sym)| (svc.as_str(), sym.as_str()))
            .collect();
        edges.push((awkward_service_uid.as_str(), awkward_symbol_uid.as_str()));

        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("service_has_symbol.csv");
        write_edge_pair_csv(&edges, &csv_path).unwrap();
        assert_fixture_shape(&csv_path);

        store.batch_insert_service_symbol_edges(&edges).unwrap();

        let linked = string_pairs(
            &store,
            "MATCH (svc:Service)-[:SERVICE_HAS_SYMBOL]->(s:Symbol) RETURN svc.uid, s.uid",
        );
        assert_eq!(linked.len(), edges.len(), "edge count changed");
        assert_eq!(
            linked.get(&awkward_service_uid),
            Some(&awkward_symbol_uid),
            "COPY SERVICE_HAS_SYMBOL split a quoted UID"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::copy_from_tests::{DIALECT_SAMPLE_ROWS, assert_fixture_shape, plain_symbol};
    use super::*;

    fn resolved_batch_fixture() -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        let mut symbols: Vec<_> = (0..4).map(plain_symbol).collect();
        symbols[3].repo_uid = "repo:peer".to_owned();
        store.batch_insert_symbols(&symbols).unwrap();
        let conn = store.conn().unwrap();
        conn.query("CREATE (:Contract {uid: 'contract:bulk'})")
            .unwrap();
        conn.query("CREATE (:Note {uid: 'note:bulk:a'})").unwrap();
        conn.query("CREATE (:Note {uid: 'note:bulk:b'})").unwrap();
        drop(conn);
        store
    }

    fn resolved_batch_rows(store: &GraphStore, families: &[EdgeType]) -> Vec<String> {
        let conn = store.conn().unwrap();
        let mut rows = Vec::new();
        for family in families {
            let (source, target) = resolved_edge_labels(*family).unwrap();
            let relationship = family.rel_table_name();
            let extra = if *family == EdgeType::CrossRepoLink {
                ", r.link_type"
            } else {
                ""
            };
            for row in conn.query(&format!(
                "MATCH (a:{source})-[r:{relationship}]->(b:{target}) RETURN a.uid, b.uid, r.confidence, r.evidence{extra}"
            )).unwrap() {
                rows.push(format!("{relationship}:{row:?}"));
            }
        }
        rows.sort();
        rows
    }

    #[test]
    fn legacy_fallback_refresh_keeps_stronger_and_out_of_scope_calls() {
        use nestweaver_schema::EdgeEvidence;

        let store = GraphStore::in_memory().unwrap();
        let mut symbols: Vec<_> = (1..=4).map(plain_symbol).collect();
        symbols[1].file_path = "other.rs".into();
        store.batch_insert_symbols(&symbols).unwrap();
        let call = |source: usize, target: usize, kind: &str, confidence| ResolvedEdge {
            source_uid: symbols[source].uid.clone(),
            target_uid: symbols[target].uid.clone(),
            edge_type: EdgeType::Calls,
            confidence,
            link_type: None,
            evidence: vec![EdgeEvidence {
                kind: kind.into(),
                weight: confidence,
                note: None,
            }],
        };
        store
            .batch_insert_edges(&[
                call(0, 2, "same_package", 0.35),
                call(0, 3, "type_aware", 0.90),
                call(1, 2, "same_package", 0.35),
            ])
            .unwrap();
        let txn = store.begin_transaction().unwrap();
        GraphStore::replace_same_package_calls_on(
            &txn,
            &symbols[0].repo_uid,
            &[&symbols[0].file_path],
            &[
                call(0, 2, "same_package_ambiguous", 0.30),
                call(0, 3, "same_package_ambiguous", 0.30),
            ],
        )
        .unwrap();
        store.commit_transaction(&txn).unwrap();
        drop(txn);

        let edges = store.load_typed_edges().unwrap();
        assert_eq!(edges.len(), 3, "{edges:?}");
        for (source, target, evidence) in [
            (0, 2, r#""kind":"same_package_ambiguous""#),
            (0, 3, r#""kind":"type_aware""#),
            (1, 2, r#""kind":"same_package""#),
        ] {
            assert!(
                edges.iter().any(|edge| {
                    edge.0 == symbols[source].uid
                        && edge.1 == symbols[target].uid
                        && edge.4.contains(evidence)
                }),
                "{edges:?}"
            );
        }
    }

    #[test]
    fn resolved_edge_batch_actual_plan_uses_two_correlated_primary_key_lookups() {
        struct CaptureGuard;
        impl Drop for CaptureGuard {
            fn drop(&mut self) {
                RESOLVED_EDGE_BATCH_PLANS.with(|capture| {
                    capture.borrow_mut().take();
                });
            }
        }
        let store = GraphStore::in_memory().unwrap();
        store
            .batch_insert_symbols(&(0..4000).map(plain_symbol).collect::<Vec<_>>())
            .unwrap();
        let edges: Vec<_> = (0..1024)
            .map(|i| ResolvedEdge {
                source_uid: plain_symbol(i).uid,
                target_uid: plain_symbol((i * 17 + 1) % 4000).uid,
                edge_type: EdgeType::Calls,
                confidence: 0.75,
                link_type: None,
                evidence: Vec::new(),
            })
            .collect();
        RESOLVED_EDGE_BATCH_PLANS.with(|capture| {
            *capture.borrow_mut() = Some(Vec::new());
        });
        let guard = CaptureGuard;
        // Capture EXPLAIN from the actual production query and bound rows,
        // without reconstructing either in a test-only copy of the query.
        store.batch_insert_edges(&edges).unwrap();
        let plans = RESOLVED_EDGE_BATCH_PLANS.with(|capture| capture.borrow_mut().take().unwrap());
        drop(guard);
        assert_eq!(plans.iter().map(|(rows, _)| rows).sum::<usize>(), 1024);
        assert_eq!(
            plans.len(),
            1024_usize.div_ceil(RESOLVED_EDGE_ROWS_PER_STATEMENT)
        );
        for (rows, plan) in plans {
            assert!(rows <= RESOLVED_EDGE_ROWS_PER_STATEMENT);
            assert_eq!(
                plan.matches("QUERY_PRIMARY_KEY_LOOKUP").count(),
                2,
                "{plan}"
            );
            assert!(
                !plan.contains("SCAN_NODE_TABLE"),
                "endpoint full scan: {plan}"
            );
            assert!(
                !plan.contains("CROSS_PRODUCT"),
                "endpoint cartesian product: {plan}"
            );
        }
        assert_eq!(store.load_typed_edges().unwrap().len(), 1024);
    }

    #[test]
    fn resolved_edge_batch_matches_prepared_all_families_duplicates_and_db_endpoints() {
        let prepared = resolved_batch_fixture();
        let batched = resolved_batch_fixture();
        let families = [
            EdgeType::Calls,
            EdgeType::Imports,
            EdgeType::Extends,
            EdgeType::Implements,
            EdgeType::Includes,
            EdgeType::Uses,
            EdgeType::Accesses,
            EdgeType::MemberOf,
            EdgeType::CrossRepoLink,
            EdgeType::ImplementsContract,
            EdgeType::Supersedes,
            EdgeType::DependsOn,
            EdgeType::CausedBy,
            EdgeType::RelatesTo,
        ];
        let mut edges = Vec::new();
        for family in families {
            let (source, target) = resolved_edge_labels(family).unwrap();
            for i in 0..80 {
                edges.push(ResolvedEdge {
                    source_uid: if source == "Note" {
                        "note:bulk:a".into()
                    } else {
                        plain_symbol(i % 2).uid
                    },
                    // Includes a DB-resident peer outside the source repo and
                    // outside the set of nodes created by this edge batch.
                    target_uid: match target {
                        "Note" => "note:bulk:b".into(),
                        "Contract" => "contract:bulk".into(),
                        _ => plain_symbol(3).uid,
                    },
                    edge_type: family,
                    confidence: if i % 2 == 0 { 0.37 } else { 1.0 },
                    link_type: if family == EdgeType::CrossRepoLink {
                        match i % 3 {
                            0 => Some(nestweaver_schema::CrossRepoLinkType::SharedImport),
                            1 => Some(nestweaver_schema::CrossRepoLinkType::ContractMatch),
                            _ => None,
                        }
                    } else {
                        None
                    },
                    evidence: if i == 79 {
                        vec![nestweaver_schema::EdgeEvidence {
                            kind: "quoted, \"evidence\"\nλ".into(),
                            weight: 0.625,
                            note: Some("Unicode 日本語\r\nsecond line".into()),
                        }]
                    } else {
                        Vec::new()
                    },
                });
            }
        }
        // Missing and wrong-label endpoints have MATCH's zero-row semantics.
        for (source, target) in [
            ("missing".to_owned(), plain_symbol(3).uid),
            ("note:bulk:a".to_owned(), "contract:bulk".to_owned()),
        ] {
            edges.push(ResolvedEdge {
                source_uid: source,
                target_uid: target,
                edge_type: EdgeType::Calls,
                confidence: 0.5,
                link_type: None,
                evidence: Vec::new(),
            });
        }
        assert!(edges.len() >= RESOLVED_EDGE_BATCH_THRESHOLD);
        let conn = prepared.begin_transaction().unwrap();
        GraphStore::batch_insert_edges_prepared_on(&conn, &edges).unwrap();
        prepared.commit_transaction(&conn).unwrap();
        batched.batch_insert_edges(&edges).unwrap();
        let expected = resolved_batch_rows(&prepared, &families);
        let actual = resolved_batch_rows(&batched, &families);
        assert_eq!(expected.len(), actual.len());
        for (i, (expected, actual)) in expected.iter().zip(&actual).enumerate() {
            assert_eq!(
                expected, actual,
                "exact native property mismatch at row {i}"
            );
        }
        assert_eq!(
            resolved_batch_rows(&batched, &families).len(),
            80 * families.len()
        );
        // Append semantics preserve duplicate evidence-bearing edges too.
        batched.batch_insert_edges(&edges).unwrap();
        assert_eq!(
            resolved_batch_rows(&batched, &families).len(),
            160 * families.len()
        );
    }

    #[test]
    fn resolved_edge_batch_preserves_absent_evidence_and_link_type_as_empty_strings() {
        let store = resolved_batch_fixture();
        let edges = vec![
            ResolvedEdge {
                source_uid: plain_symbol(0).uid,
                target_uid: plain_symbol(1).uid,
                edge_type: EdgeType::CrossRepoLink,
                confidence: 0.8,
                link_type: None,
                evidence: Vec::new(),
            };
            RESOLVED_EDGE_BATCH_THRESHOLD
        ];
        store.batch_insert_edges(&edges).unwrap();
        let conn = store.conn().unwrap();
        let rows: Vec<_> = conn
            .query("MATCH ()-[r:CROSS_REPO_LINK]->() RETURN r.evidence, r.link_type")
            .unwrap()
            .collect();
        assert_eq!(rows.len(), RESOLVED_EDGE_BATCH_THRESHOLD);
        for row in rows {
            assert_eq!(
                row[0],
                lbug::Value::String(String::new()),
                "evidence must be STRING, never NULL"
            );
            assert_eq!(
                row[1],
                lbug::Value::String(String::new()),
                "link_type must be STRING, never NULL"
            );
        }
    }

    #[test]
    fn resolved_edge_batch_sees_uncommitted_endpoints_and_rolls_back_with_owner() {
        let store = resolved_batch_fixture();
        let conn = store.begin_transaction().unwrap();
        conn.query("CREATE (:Symbol {uid: 'symbol:uncommitted'})")
            .unwrap();
        let edges = vec![
            ResolvedEdge {
                source_uid: plain_symbol(0).uid,
                target_uid: "symbol:uncommitted".into(),
                edge_type: EdgeType::Calls,
                confidence: 0.8,
                link_type: None,
                evidence: Vec::new()
            };
            RESOLVED_EDGE_BATCH_THRESHOLD
        ];
        GraphStore::batch_insert_edges_on(&conn, &edges).unwrap();
        let row = conn
            .query("MATCH ()-[r:CALLS]->() RETURN count(r)")
            .unwrap()
            .next()
            .unwrap();
        assert_eq!(
            row[0],
            lbug::Value::Int64(RESOLVED_EDGE_BATCH_THRESHOLD as i64)
        );
        store.rollback_transaction(&conn).unwrap();
        assert!(resolved_batch_rows(&store, &[EdgeType::Calls]).is_empty());
    }

    #[test]
    fn resolved_edge_batch_validates_unsupported_tail_before_mutation_and_rolls_back_late_failure()
    {
        for size in [1, RESOLVED_EDGE_BATCH_THRESHOLD] {
            let store = resolved_batch_fixture();
            let mut edges = vec![
                ResolvedEdge {
                    source_uid: plain_symbol(0).uid,
                    target_uid: plain_symbol(1).uid,
                    edge_type: EdgeType::Calls,
                    confidence: 0.8,
                    link_type: None,
                    evidence: Vec::new()
                };
                size
            ];
            let mut invalid = edges[0].clone();
            invalid.edge_type = EdgeType::Contains;
            edges.push(invalid);
            let conn = store.begin_transaction().unwrap();
            assert!(GraphStore::batch_insert_edges_on(&conn, &edges).is_err());
            store.rollback_transaction(&conn).unwrap();
            assert!(resolved_batch_rows(&store, &[EdgeType::Calls]).is_empty());
        }
        let store = resolved_batch_fixture();
        // Retain an incumbent while removing every large-batch row after a
        // later caller query fails and the engine aborts the transaction.
        store
            .insert_edge(&ResolvedEdge {
                source_uid: plain_symbol(0).uid,
                target_uid: plain_symbol(1).uid,
                edge_type: EdgeType::Calls,
                confidence: 0.25,
                link_type: None,
                evidence: Vec::new(),
            })
            .unwrap();
        let before = resolved_batch_rows(&store, &[EdgeType::Calls]);
        assert_eq!(before.len(), 1);
        let edges = vec![
            ResolvedEdge {
                source_uid: plain_symbol(0).uid,
                target_uid: plain_symbol(1).uid,
                edge_type: EdgeType::Calls,
                confidence: 0.8,
                link_type: None,
                evidence: Vec::new(),
            };
            RESOLVED_EDGE_BATCH_THRESHOLD
        ];
        // Explicit rollback must restore the same live handle, even when the
        // relationship already had committed in-memory rows.
        let conn = store.begin_transaction().unwrap();
        GraphStore::batch_insert_edges_on(&conn, &edges).unwrap();
        store.rollback_transaction(&conn).unwrap();
        drop(conn);
        assert_eq!(resolved_batch_rows(&store, &[EdgeType::Calls]), before);

        let conn = store.begin_transaction().unwrap();
        GraphStore::batch_insert_edges_on(&conn, &edges).unwrap();
        let row = conn
            .query("MATCH ()-[r:CALLS]->() RETURN count(r)")
            .unwrap()
            .next()
            .unwrap();
        assert_eq!(
            row[0],
            lbug::Value::Int64((RESOLVED_EDGE_BATCH_THRESHOLD + 1) as i64)
        );
        let Err(error) = conn.query("CREATE (:MissingResolvedEdgeBatchNode {uid: 'late-failure'})")
        else {
            panic!("the late caller query must fail after successful batched insertion");
        };
        assert!(
            error.to_string().contains("MissingResolvedEdgeBatchNode"),
            "{error}"
        );
        if let Err(rollback) = store.rollback_transaction(&conn) {
            assert!(
                rollback
                    .to_string()
                    .contains("No active transaction for ROLLBACK"),
                "{rollback}"
            );
        }
        drop(conn);
        assert_eq!(
            resolved_batch_rows(&store, &[EdgeType::Calls]),
            before,
            "late caller failure must remove all batched rows and retain the incumbent on the live handle"
        );
    }

    #[test]
    fn resolved_edge_batch_prepares_all_schema_families_before_writing() {
        let store = resolved_batch_fixture();
        store.conn().unwrap().query("DROP TABLE USES").unwrap();
        let mut edges = vec![
            ResolvedEdge {
                source_uid: plain_symbol(0).uid,
                target_uid: plain_symbol(1).uid,
                edge_type: EdgeType::Calls,
                confidence: 0.8,
                link_type: None,
                evidence: Vec::new(),
            };
            RESOLVED_EDGE_BATCH_THRESHOLD
        ];
        let mut missing = edges[0].clone();
        missing.edge_type = EdgeType::Uses;
        edges.push(missing);
        let conn = store.begin_transaction().unwrap();
        let error = GraphStore::batch_insert_edges_on(&conn, &edges).unwrap_err();
        assert!(
            error.to_string().contains("prepare resolved edge USES"),
            "{error}"
        );
        if let Err(rollback) = store.rollback_transaction(&conn) {
            assert!(
                rollback
                    .to_string()
                    .contains("No active transaction for ROLLBACK"),
                "{rollback}"
            );
        }
        drop(conn);
        assert!(resolved_batch_rows(&store, &[EdgeType::Calls]).is_empty());
    }

    fn seed_classified_vault(store: &GraphStore, vault_uid: &str) {
        store
            .insert_vault(&Vault {
                uid: vault_uid.to_string(),
                name: "classified".to_string(),
                root_path: format!("/{vault_uid}"),
                instance_id: "classified".to_string(),
            })
            .unwrap();
        store
            .insert_note(&Note {
                uid: format!("note:{vault_uid}:one"),
                vault_uid: vault_uid.to_string(),
                file_path: "one.md".to_string(),
                title: "One".to_string(),
                note_kind: nestweaver_schema::NoteKind::General,
                word_count: 1,
                content_hash: "one".to_string(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        store
            .insert_tag(&Tag {
                uid: format!("tag:{vault_uid}:one"),
                vault_uid: vault_uid.to_string(),
                name: "one".to_string(),
            })
            .unwrap();
    }

    /// The repo-wide resolved-edge clear deletes exactly the resolved rel
    /// types for exactly the named repo: edges sourced from other repos
    /// survive (including edges INTO the named repo), and CROSS_REPO_LINK —
    /// deliberately excluded from the resolved-edge list — survives even for
    /// the named repo.
    #[test]
    fn delete_resolved_edges_for_repo_scopes_by_repo_and_rel_type() {
        let store = GraphStore::in_memory().expect("store");

        let sym = |uid: &str, repo: &str| Symbol {
            uid: uid.to_string(),
            name: uid.to_string(),
            kind: nestweaver_schema::SymbolKind::Function,
            repo_uid: repo.to_string(),
            file_path: format!("{uid}.js"),
            start_line: 1,
            end_line: 1,
            signature: String::new(),
            summary: None,
            content_hash: uid.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: nestweaver_schema::Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let edge = |src: &str, tgt: &str, ty: EdgeType| ResolvedEdge {
            source_uid: src.to_string(),
            target_uid: tgt.to_string(),
            edge_type: ty,
            confidence: 1.0,
            link_type: None,
            evidence: Vec::new(),
        };

        for s in [
            sym("a1", "repo:a"),
            sym("a2", "repo:a"),
            sym("b1", "repo:b"),
            sym("b2", "repo:b"),
        ] {
            store.insert_symbol(&s).unwrap();
        }
        store
            .insert_edge(&edge("a1", "a2", EdgeType::Calls))
            .unwrap();
        store
            .insert_edge(&edge("a1", "a2", EdgeType::MemberOf))
            .unwrap();
        store
            .insert_edge(&edge("b1", "b2", EdgeType::Calls))
            .unwrap();
        store
            .insert_edge(&edge("b1", "a1", EdgeType::Calls))
            .unwrap();
        let mut cross = edge("a1", "b1", EdgeType::CrossRepoLink);
        cross.link_type = Some(nestweaver_schema::CrossRepoLinkType::SharedImport);
        store.insert_edge(&cross).unwrap();

        store.delete_resolved_edges_for_repo("repo:a").unwrap();

        let remaining: std::collections::HashSet<(String, String, String)> = store
            .load_typed_edges()
            .unwrap()
            .into_iter()
            .map(|(src, tgt, ty, _conf, _ev)| (src, tgt, ty))
            .collect();
        assert_eq!(
            remaining,
            [
                ("b1".to_string(), "b2".to_string(), "CALLS".to_string()),
                ("b1".to_string(), "a1".to_string(), "CALLS".to_string()),
            ]
            .into_iter()
            .collect(),
            "only repo:a's resolved edges (CALLS, MEMBER_OF) may be deleted"
        );
        // CROSS_REPO_LINK is deliberately outside the resolved-edge list and
        // must survive even for the named repo. (`load_typed_edges` only
        // walks ALL_SYMBOL_EDGE_TYPES, so assert via the dedicated reader.)
        let cross_links = store.list_all_cross_repo_links(10).unwrap();
        assert_eq!(
            cross_links.len(),
            1,
            "the CROSS_REPO_LINK from repo:a must survive the repo-wide clear"
        );
    }

    /// nw-112: a merge must CONSERVE the wikilink graph.
    ///
    /// `reparent_vault` captures notes, headings, sections, tags and their edges
    /// before the cascade delete, then re-inserts them — but it never captured
    /// wikilink edges, so the cascade destroyed them and nothing put them back.
    /// On the real brain this took wikilinks 2,067 -> 0 while the command
    /// printed success and exited 0: backlinks, broken-link detection and the
    /// graph view all went silently empty.
    #[test]
    fn merge_conserves_the_wikilink_graph() {
        let store = GraphStore::in_memory().expect("store");

        let vault_uid = "vlt:old:aaaa";
        store
            .insert_vault(&Vault {
                uid: vault_uid.to_string(),
                name: "brain".to_string(),
                root_path: "/brain".to_string(),
                instance_id: "old".to_string(),
            })
            .unwrap();

        // Two notes, each with one section, and a wikilink from A's section to B.
        for (n, title) in [("a", "Alpha"), ("b", "Beta")] {
            store
                .insert_note(&Note {
                    uid: format!("note:{vault_uid}:{n}"),
                    vault_uid: vault_uid.to_string(),
                    file_path: format!("{n}.md"),
                    title: title.to_string(),
                    note_kind: nestweaver_schema::NoteKind::General,
                    word_count: 1,
                    content_hash: n.to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
            store
                .insert_section(&Section {
                    uid: format!("sec:{vault_uid}:{n}"),
                    note_uid: format!("note:{vault_uid}:{n}"),
                    heading_uid: None,
                    start_line: 1,
                    end_line: 2,
                    text_hash: n.to_string(),
                    text_content: format!("body {n}"),
                    word_count: 2,
                    pagerank_score: None,
                })
                .unwrap();
            let note_uid = format!("note:{vault_uid}:{n}");
            let sec_uid = format!("sec:{vault_uid}:{n}");
            store
                .batch_insert_note_section_edges(&[(note_uid.as_str(), sec_uid.as_str())])
                .unwrap();
            store
                .batch_insert_vault_note_edges(&[(vault_uid, note_uid.as_str())])
                .unwrap();
        }

        let src_sec = format!("sec:{vault_uid}:a");
        let dst_note = format!("note:{vault_uid}:b");
        store
            .batch_insert_wikilink_to_note_edges(&[(
                src_sec.as_str(),
                dst_note.as_str(),
                1.0f32,
                "Beta",
                "Beta",
            )])
            .unwrap();

        let before = store.count_wikilink_edges().unwrap();
        assert_eq!(before, 1, "fixture must start with a wikilink");

        store.merge_instance_ids("old", "new").unwrap();

        let after = store.count_wikilink_edges().unwrap();
        assert_eq!(
            after, before,
            "merge destroyed the wikilink graph: {before} -> {after}"
        );
    }

    #[test]
    fn whole_incremental_refresh_failure_preserves_both_incumbents_and_generation() {
        let store = GraphStore::in_memory().expect("store");
        let vault_uid = "vlt:replace:atomic";
        store
            .insert_vault(&Vault {
                uid: vault_uid.to_string(),
                name: "brain".to_string(),
                root_path: "/brain".to_string(),
                instance_id: "test".to_string(),
            })
            .unwrap();
        let incumbent = |suffix: &str| Note {
            uid: format!("note:vlt:replace:atomic:{suffix}"),
            vault_uid: vault_uid.to_string(),
            file_path: format!("{suffix}.md"),
            title: format!("Incumbent {suffix}"),
            note_kind: nestweaver_schema::NoteKind::General,
            word_count: 1,
            content_hash: "old".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        let old_a = incumbent("a");
        let old_b = incumbent("b");
        for note in [&old_a, &old_b] {
            store.insert_note(note).unwrap();
            store.insert_vault_note_edge(vault_uid, &note.uid).unwrap();
        }
        let old_section = Section {
            uid: format!("sec:{vault_uid}:a"),
            note_uid: old_a.uid.clone(),
            heading_uid: None,
            start_line: 1,
            end_line: 2,
            text_hash: "old-section".to_string(),
            text_content: "[[Incumbent b]] #old".to_string(),
            word_count: 2,
            pagerank_score: None,
        };
        store.insert_section(&old_section).unwrap();
        store
            .batch_insert_note_section_edges(&[(old_a.uid.as_str(), old_section.uid.as_str())])
            .unwrap();
        store
            .batch_insert_wikilink_to_note_edges(&[(
                old_section.uid.as_str(),
                old_b.uid.as_str(),
                1.0,
                "Incumbent b",
                "Incumbent b",
            )])
            .unwrap();
        let old_tag = Tag {
            uid: format!("tag:{vault_uid}:old"),
            vault_uid: vault_uid.to_string(),
            name: "old".to_string(),
        };
        store.insert_tag(&old_tag).unwrap();
        store
            .batch_insert_note_tag_edges(&[(old_a.uid.as_str(), old_tag.uid.as_str())])
            .unwrap();
        store
            .insert_unresolved_wikilink(
                "unresolved:old",
                &old_a.uid,
                &old_a.file_path,
                &old_a.title,
                "Missing",
            )
            .unwrap();
        let generation = store.graph_generation();
        let replacement = Note {
            title: "Replacement".to_string(),
            content_hash: "new".to_string(),
            ..old_a.clone()
        };
        let error = store
            .incremental_vault_refresh_atomically(
                &Vault {
                    uid: vault_uid.to_string(),
                    name: "new-name".to_string(),
                    root_path: "/new-root".to_string(),
                    instance_id: "new-instance".to_string(),
                },
                &[old_a.uid.clone(), old_b.uid.clone()],
                &[],
                &[replacement.clone(), replacement],
                &[],
                &[],
                &[(vault_uid, old_a.uid.as_str())],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
            )
            .expect_err("duplicate replacement UID must fail after the staged delete");
        assert!(!error.to_string().is_empty());

        let notes = store.list_notes(Some(vault_uid)).unwrap();
        assert_eq!(notes.len(), 2);
        assert!(notes.iter().any(|note| note.title == "Incumbent a"));
        assert!(notes.iter().any(|note| note.title == "Incumbent b"));
        assert!(notes.iter().all(|note| note.content_hash == "old"));
        let vault = store.lookup_vault(vault_uid).unwrap();
        assert_eq!(vault.name, "brain");
        assert_eq!(vault.root_path, "/brain");
        assert_eq!(vault.instance_id, "test");
        assert_eq!(store.count_wikilink_edges().unwrap(), 1);
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 1);
        assert_eq!(store.list_tags(Some(vault_uid)).unwrap().len(), 1);
        assert_eq!(store.graph_generation(), generation);
    }

    #[test]
    fn vault_cascade_outcome_pre_delete_failure_rolls_back() {
        let store = GraphStore::in_memory().unwrap();
        let vault_uid = "vlt:classified:rollback";
        seed_classified_vault(&store, vault_uid);

        let error = store
            .delete_vault_cascade_with_classified_outcome_and_faults(
                vault_uid,
                VaultCascadeFaults {
                    before_delete: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

        assert!(error.to_string().contains("before delete"));
        assert!(
            store
                .list_vaults(None)
                .unwrap()
                .iter()
                .any(|v| v.uid == vault_uid)
        );
        assert_eq!(store.list_notes(Some(vault_uid)).unwrap().len(), 1);
        assert_eq!(store.list_tags(Some(vault_uid)).unwrap().len(), 1);
    }

    #[test]
    fn vault_cascade_outcome_commit_failure_wholly_live_is_proved_no_change() {
        let store = GraphStore::in_memory().unwrap();
        let vault_uid = "vlt:classified:commit-live";
        seed_classified_vault(&store, vault_uid);

        let error = store
            .delete_vault_cascade_with_classified_outcome_and_faults(
                vault_uid,
                VaultCascadeFaults {
                    commit_before: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

        assert!(error.to_string().contains("commit"));
        assert!(
            store
                .list_vaults(None)
                .unwrap()
                .iter()
                .any(|v| v.uid == vault_uid)
        );
        assert_eq!(store.list_notes(Some(vault_uid)).unwrap().len(), 1);
        assert_eq!(store.list_tags(Some(vault_uid)).unwrap().len(), 1);
    }

    #[test]
    fn vault_cascade_outcome_commit_failure_wholly_absent_is_complete_with_warning() {
        let store = GraphStore::in_memory().unwrap();
        let vault_uid = "vlt:classified:commit-absent";
        seed_classified_vault(&store, vault_uid);

        let outcome = store
            .delete_vault_cascade_with_classified_outcome_and_faults(
                vault_uid,
                VaultCascadeFaults {
                    commit_after: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedComplete);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.notes_deleted, 1);
        assert_eq!(outcome.primary_failure, None);
        assert_eq!(outcome.mutation_warnings.len(), 1);
        assert!(
            !store
                .list_vaults(None)
                .unwrap()
                .iter()
                .any(|v| v.uid == vault_uid)
        );
        assert!(store.list_notes(Some(vault_uid)).unwrap().is_empty());
        assert!(store.list_tags(Some(vault_uid)).unwrap().is_empty());
    }

    #[test]
    fn vault_cascade_outcome_commit_failure_with_failed_probe_is_ambiguous() {
        let store = GraphStore::in_memory().unwrap();
        let vault_uid = "vlt:classified:probe";
        seed_classified_vault(&store, vault_uid);

        let outcome = store
            .delete_vault_cascade_with_classified_outcome_and_faults(
                vault_uid,
                VaultCascadeFaults {
                    commit_after: true,
                    probe: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::Ambiguous);
        assert!(!outcome.confirmed_changed);
        assert!(outcome.primary_failure.is_some());
        assert!(outcome.mutation_warnings.is_empty());
        assert!(
            !store
                .list_vaults(None)
                .unwrap()
                .iter()
                .any(|v| v.uid == vault_uid)
        );
    }

    #[test]
    fn vault_cascade_outcome_missing_vault_is_confirmed_no_change() {
        let store = GraphStore::in_memory().unwrap();

        let outcome = store
            .delete_vault_cascade_with_classified_outcome("vlt:classified:missing")
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::ConfirmedNoChange);
        assert!(!outcome.confirmed_changed);
        assert_eq!(outcome.value.notes_deleted, 0);
        assert_eq!(outcome.primary_failure, None);
        assert!(outcome.mutation_warnings.is_empty());
    }

    fn seed_classified_repo(store: &GraphStore, repo_uid: &str) {
        store
            .insert_repo(&Repo {
                uid: repo_uid.to_string(),
                url: format!("https://example.invalid/{repo_uid}"),
                indexed_sha: "classified".to_string(),
                staleness_commits_behind: 0,
                instance_id: "classified".to_string(),
                name: Some(repo_uid.to_string()),
                root_path: None,
            })
            .unwrap();
        store
            .insert_file(&File {
                uid: format!("file:{repo_uid}:one"),
                path: "src/one.rs".to_string(),
                repo_uid: repo_uid.to_string(),
                content_hash: "one".to_string(),
            })
            .unwrap();
        store
            .insert_symbol(&Symbol {
                uid: format!("sym:{repo_uid}:one"),
                name: "one".to_string(),
                kind: nestweaver_schema::SymbolKind::Function,
                repo_uid: repo_uid.to_string(),
                file_path: "src/one.rs".to_string(),
                start_line: 1,
                end_line: 1,
                signature: "fn one()".to_string(),
                summary: None,
                content_hash: "one".to_string(),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: nestweaver_schema::Visibility::Inferred,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            })
            .unwrap();
        store
            .insert_service(&Service {
                uid: format!("svc:{repo_uid}:one"),
                name: "one".to_string(),
                repo_uid: repo_uid.to_string(),
                summary: None,
                summary_hash: None,
                embedding: None,
            })
            .unwrap();
        store
            .insert_contract(&Contract {
                uid: format!("contract:{repo_uid}:one"),
                kind: "rest-endpoint".to_string(),
                verb: Some("GET".to_string()),
                path: Some("/one".to_string()),
                operation_id: None,
                repo_uid: repo_uid.to_string(),
                source_path: "openapi.yaml".to_string(),
                confidence: 1.0,
            })
            .unwrap();
    }

    #[test]
    fn classified_repo_delete_empty_target_is_confirmed_no_change() {
        let store = GraphStore::in_memory().unwrap();

        let outcome = store
            .delete_repo_cascade_with_outcome("repo:classified:missing")
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::ConfirmedNoChange);
        assert!(!outcome.confirmed_changed);
        assert_eq!(outcome.value.files_deleted, 0);
        assert_eq!(outcome.value.symbols_deleted, 0);
        assert_eq!(outcome.primary_failure, None);
    }

    #[test]
    fn classified_repo_delete_bulk_commit_ack_failure_continues_from_exact_absence() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = "repo:classified:bulk-ack";
        seed_classified_repo(&store, repo_uid);

        let outcome = store
            .delete_repo_cascade_with_outcome_and_faults(
                repo_uid,
                RepoCascadeFaults {
                    bulk_commit_after: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedComplete);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.files_deleted, 1);
        assert_eq!(outcome.value.symbols_deleted, 1);
        assert_eq!(outcome.mutation_warnings.len(), 1);
        assert!(store.lookup_repo(repo_uid).unwrap().is_none());
    }

    #[test]
    fn classified_repo_delete_failure_after_committed_bulk_retains_partial_counts() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = "repo:classified:after-bulk";
        seed_classified_repo(&store, repo_uid);

        let outcome = store
            .delete_repo_cascade_with_outcome_and_faults(
                repo_uid,
                RepoCascadeFaults {
                    after_bulk: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedPartial);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.files_deleted, 1);
        assert_eq!(outcome.value.symbols_deleted, 1);
        assert!(outcome.primary_failure.is_some());
        assert!(store.list_files_by_repo(repo_uid).unwrap().is_empty());
        assert!(store.lookup_symbols_by_repo(repo_uid).unwrap().is_empty());
        assert!(store.lookup_repo(repo_uid).unwrap().is_some());
        assert_eq!(
            store
                .list_services(None)
                .unwrap()
                .into_iter()
                .filter(|service| service.repo_uid == repo_uid)
                .count(),
            1
        );
        assert_eq!(store.list_contracts(Some(repo_uid)).unwrap().len(), 1);
    }

    #[test]
    fn classified_repo_delete_root_failure_reports_children_absent_root_live() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = "repo:classified:root";
        seed_classified_repo(&store, repo_uid);

        let outcome = store
            .delete_repo_cascade_with_outcome_and_faults(
                repo_uid,
                RepoCascadeFaults {
                    before_root: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedPartial);
        assert!(outcome.confirmed_changed);
        assert!(store.lookup_repo(repo_uid).unwrap().is_some());
        assert!(store.list_files_by_repo(repo_uid).unwrap().is_empty());
        assert!(store.lookup_symbols_by_repo(repo_uid).unwrap().is_empty());
        assert!(store.list_contracts(Some(repo_uid)).unwrap().is_empty());
    }

    #[test]
    fn classified_repo_delete_root_only_failure_is_proved_no_change_error() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = "repo:classified:root-only";
        store
            .insert_repo(&Repo {
                uid: repo_uid.to_string(),
                url: "https://example.invalid/root-only".to_string(),
                indexed_sha: "classified".to_string(),
                staleness_commits_behind: 0,
                instance_id: "classified".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();

        let error = store
            .delete_repo_cascade_with_outcome_and_faults(
                repo_uid,
                RepoCascadeFaults {
                    before_root: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

        assert!(error.to_string().contains("before Repo root"));
        assert!(store.lookup_repo(repo_uid).unwrap().is_some());
    }

    #[test]
    fn classified_repo_delete_final_ack_failure_is_complete_with_warning() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = "repo:classified:root-ack";
        seed_classified_repo(&store, repo_uid);

        let outcome = store
            .delete_repo_cascade_with_outcome_and_faults(
                repo_uid,
                RepoCascadeFaults {
                    root_ack_after: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedComplete);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.primary_failure, None);
        assert_eq!(outcome.mutation_warnings.len(), 1);
        assert!(store.lookup_repo(repo_uid).unwrap().is_none());
    }

    #[test]
    fn classified_repo_delete_probe_failure_is_ambiguous_after_confirmed_bulk() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = "repo:classified:probe";
        seed_classified_repo(&store, repo_uid);

        let outcome = store
            .delete_repo_cascade_with_outcome_and_faults(
                repo_uid,
                RepoCascadeFaults {
                    after_bulk: true,
                    probe: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::Ambiguous);
        assert!(outcome.confirmed_changed);
        assert!(outcome.primary_failure.is_some());
    }

    #[test]
    fn legacy_mutation_result_surfaces_partial_and_ambiguous_as_errors() {
        // The legacy `purge_instance` / `merge_instance_ids` wrappers route
        // through `legacy_mutation_result` (like `delete_vault_cascade`), so a
        // CommittedPartial or Ambiguous disposition must surface as `Err`
        // instead of being swallowed into a reported success.
        fn outcome(
            disposition: MutationDisposition,
            primary_failure: Option<MutationFailure>,
        ) -> MutationOutcome<usize> {
            MutationOutcome {
                disposition,
                confirmed_changed: true,
                value: 1,
                primary_failure,
                mutation_warnings: Vec::new(),
            }
        }

        let complete = GraphStore::legacy_mutation_result(Ok(outcome(
            MutationDisposition::CommittedComplete,
            None,
        )));
        assert_eq!(complete.unwrap(), 1);

        let no_change = GraphStore::legacy_mutation_result(Ok(outcome(
            MutationDisposition::ConfirmedNoChange,
            None,
        )));
        assert_eq!(no_change.unwrap(), 1);

        let partial = GraphStore::legacy_mutation_result(Ok(outcome(
            MutationDisposition::CommittedPartial,
            Some(MutationFailure::new("stage-partial", "partial failure")),
        )))
        .unwrap_err();
        assert!(partial.to_string().contains("partial failure"));

        let ambiguous = GraphStore::legacy_mutation_result(Ok(outcome(
            MutationDisposition::Ambiguous,
            Some(MutationFailure::new("stage-ambiguous", "ambiguous failure")),
        )))
        .unwrap_err();
        assert!(ambiguous.to_string().contains("ambiguous failure"));

        // A partial/ambiguous outcome without its primary failure is itself an
        // error, never a silent success.
        let missing_failure = GraphStore::legacy_mutation_result(Ok(outcome(
            MutationDisposition::CommittedPartial,
            None,
        )))
        .unwrap_err();
        assert!(
            missing_failure
                .to_string()
                .contains("omitted its primary failure")
        );
    }

    #[test]
    fn legacy_purge_and_merge_wrappers_succeed_on_clean_runs() {
        // Success-path behavior of the legacy wrappers is unchanged by the
        // legacy_mutation_result routing.
        let store = GraphStore::in_memory().unwrap();
        seed_purge_repo(&store, "legacy-ok", "one");

        let purged = store.purge_instance("legacy-ok").unwrap();
        assert_eq!(purged.repos, 1);

        seed_merge_repo(&store, "legacy-merge", "one");
        let merged = store
            .merge_instance_ids("legacy-merge", "legacy-target")
            .unwrap();
        assert_eq!(merged.repos, 1);
    }

    fn seed_purge_repo(store: &GraphStore, instance_id: &str, suffix: &str) -> String {
        let uid = format!("repo:{instance_id}:{suffix}");
        store
            .insert_repo(&Repo {
                uid: uid.clone(),
                url: format!("https://example.invalid/{instance_id}/{suffix}"),
                indexed_sha: "purge".to_string(),
                staleness_commits_behind: 0,
                instance_id: instance_id.to_string(),
                name: Some(suffix.to_string()),
                root_path: None,
            })
            .unwrap();
        uid
    }

    #[test]
    fn purge_instance_second_repo_failure_retains_first_repo_count() {
        let store = GraphStore::in_memory().unwrap();
        let first = seed_purge_repo(&store, "purge-repos", "a");
        let second = seed_purge_repo(&store, "purge-repos", "b");

        let outcome = store
            .purge_instance_with_outcome_and_faults(
                "purge-repos",
                PurgeInstanceFaults {
                    before_repo: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedPartial);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.repos, 1);
        assert!(store.lookup_repo(&first).unwrap().is_none());
        assert!(store.lookup_repo(&second).unwrap().is_some());
    }

    #[test]
    fn purge_instance_vault_failure_after_repo_retains_repo_result() {
        let store = GraphStore::in_memory().unwrap();
        let repo_uid = seed_purge_repo(&store, "purge-vault", "repo");
        let vault_uid = "vlt:purge-vault:one";
        store
            .insert_vault(&Vault {
                uid: vault_uid.to_string(),
                name: "one".to_string(),
                root_path: "/purge-vault/one".to_string(),
                instance_id: "purge-vault".to_string(),
            })
            .unwrap();

        let outcome = store
            .purge_instance_with_outcome_and_faults(
                "purge-vault",
                PurgeInstanceFaults {
                    before_vault: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedPartial);
        assert_eq!(outcome.value.repos, 1);
        assert_eq!(outcome.value.vaults, 0);
        assert!(store.lookup_repo(&repo_uid).unwrap().is_none());
        assert!(
            store
                .list_vaults(None)
                .unwrap()
                .iter()
                .any(|vault| vault.uid == vault_uid)
        );
    }

    #[test]
    fn purge_instance_orphan_probe_failure_is_ambiguous_with_prior_exact_delta() {
        let store = GraphStore::in_memory().unwrap();
        let missing_repo = "repo:purge-orphans:missing";
        store
            .insert_symbol(&Symbol {
                uid: "sym:repo:purge-orphans:missing:one".to_string(),
                name: "one".to_string(),
                kind: nestweaver_schema::SymbolKind::Function,
                repo_uid: missing_repo.to_string(),
                file_path: "src/one.rs".to_string(),
                start_line: 1,
                end_line: 1,
                signature: "fn one()".to_string(),
                summary: None,
                content_hash: "one".to_string(),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: nestweaver_schema::Visibility::Inferred,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            })
            .unwrap();
        store
            .insert_file(&File {
                uid: "file:repo:purge-orphans:missing:one".to_string(),
                path: "src/one.rs".to_string(),
                repo_uid: missing_repo.to_string(),
                content_hash: "one".to_string(),
            })
            .unwrap();

        let outcome = store
            .purge_instance_with_outcome_and_faults(
                "purge-orphans",
                PurgeInstanceFaults {
                    orphan_commit_after: Some(1),
                    orphan_probe: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::Ambiguous);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.orphans_swept, 1);
        assert!(store.lookup_symbols_by_name("one").unwrap().is_empty());
        assert!(store.list_files_by_repo(missing_repo).unwrap().is_empty());
    }

    fn seed_merge_repo(store: &GraphStore, from: &str, suffix: &str) -> String {
        let url = format!("https://example.invalid/merge/{suffix}");
        let uid = repo_uid(from, &url);
        store
            .insert_repo(&Repo {
                uid: uid.clone(),
                url,
                indexed_sha: "merge".to_string(),
                staleness_commits_behind: 0,
                instance_id: from.to_string(),
                name: Some(suffix.to_string()),
                root_path: None,
            })
            .unwrap();
        uid
    }

    #[test]
    fn merge_instance_prepared_plan_failure_is_proved_no_change_error() {
        let store = GraphStore::in_memory().unwrap();
        seed_merge_repo(&store, "merge-prepared", "one");
        let plan = store
            .plan_instance_uid_remaps("merge-prepared", "merge-target")
            .unwrap();

        let error = store
            .merge_instance_ids_with_plan_and_faults(
                "merge-prepared",
                "merge-target",
                &plan,
                MergeInstanceFaults {
                    before_graph: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

        assert!(error.to_string().contains("before graph"));
        assert_eq!(
            store
                .verify_instance_uid_remap_plan_state("merge-prepared", "merge-target", &plan)
                .unwrap(),
            InstanceUidRemapPlanState::Prepared
        );
    }

    #[test]
    fn merge_instance_failure_after_first_repo_retains_partial_result() {
        let store = GraphStore::in_memory().unwrap();
        seed_merge_repo(&store, "merge-partial", "a");
        seed_merge_repo(&store, "merge-partial", "b");
        let plan = store
            .plan_instance_uid_remaps("merge-partial", "merge-target")
            .unwrap();

        let outcome = store
            .merge_instance_ids_with_plan_and_faults(
                "merge-partial",
                "merge-target",
                &plan,
                MergeInstanceFaults {
                    after_repo: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedPartial);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.repos, 1);
        assert!(outcome.primary_failure.is_some());
        assert_eq!(
            store
                .verify_instance_uid_remap_plan_state("merge-partial", "merge-target", &plan)
                .unwrap(),
            InstanceUidRemapPlanState::PartiallyApplied
        );
    }

    #[test]
    fn merge_instance_failure_after_graph_completion_is_complete_with_warning() {
        let store = GraphStore::in_memory().unwrap();
        seed_merge_repo(&store, "merge-applied", "a");
        seed_merge_repo(&store, "merge-applied", "b");
        let plan = store
            .plan_instance_uid_remaps("merge-applied", "merge-target")
            .unwrap();

        let outcome = store
            .merge_instance_ids_with_plan_and_faults(
                "merge-applied",
                "merge-target",
                &plan,
                MergeInstanceFaults {
                    after_graph: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::CommittedComplete);
        assert_eq!(outcome.value.repos, 2);
        assert_eq!(outcome.primary_failure, None);
        assert_eq!(outcome.mutation_warnings.len(), 1);
        assert_eq!(
            store
                .verify_instance_uid_remap_plan_state("merge-applied", "merge-target", &plan)
                .unwrap(),
            InstanceUidRemapPlanState::Applied
        );
    }

    #[test]
    fn merge_instance_verification_failure_after_first_repo_is_ambiguous() {
        let store = GraphStore::in_memory().unwrap();
        seed_merge_repo(&store, "merge-ambiguous", "a");
        seed_merge_repo(&store, "merge-ambiguous", "b");
        let plan = store
            .plan_instance_uid_remaps("merge-ambiguous", "merge-target")
            .unwrap();

        let outcome = store
            .merge_instance_ids_with_plan_and_faults(
                "merge-ambiguous",
                "merge-target",
                &plan,
                MergeInstanceFaults {
                    after_repo: Some(1),
                    verify: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, MutationDisposition::Ambiguous);
        assert!(outcome.confirmed_changed);
        assert_eq!(outcome.value.repos, 1);
        assert!(outcome.primary_failure.is_some());
    }

    #[test]
    fn merge_vault_collision_discard_is_complete_not_partial() {
        // Source and target vaults share a root_path; equal note counts let
        // the target win, so the source vault is intentionally discarded. The
        // discard satisfies the vault's plan remap (the predicted destination
        // is never created) — the final probe must report CommittedComplete,
        // not CommittedPartial.
        let store = GraphStore::in_memory().unwrap();
        for (uid, instance) in [
            ("vlt:merge-coll:source", "merge-coll-source"),
            ("vlt:merge-coll:target", "merge-coll-target"),
        ] {
            store
                .insert_vault(&Vault {
                    uid: uid.to_string(),
                    name: uid.to_string(),
                    root_path: "/shared/merge-coll".to_string(),
                    instance_id: instance.to_string(),
                })
                .unwrap();
            store
                .insert_note(&Note {
                    uid: format!("note:{uid}:one"),
                    vault_uid: uid.to_string(),
                    file_path: "one.md".to_string(),
                    title: "One".to_string(),
                    note_kind: nestweaver_schema::NoteKind::General,
                    word_count: 1,
                    content_hash: "one".to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }

        let outcome = store
            .merge_instance_ids_with_outcome("merge-coll-source", "merge-coll-target")
            .unwrap();

        assert_eq!(
            outcome.disposition,
            MutationDisposition::CommittedComplete,
            "intentional collision discard must not read as a partial merge: {:?}",
            outcome.primary_failure
        );
        assert_eq!(outcome.value.discarded.len(), 1);
        assert_eq!(outcome.value.discarded[0].root_path, "/shared/merge-coll");
        assert_eq!(outcome.value.discarded[0].notes_discarded, 1);
        let vaults = store.list_vaults(None).unwrap();
        assert_eq!(vaults.len(), 1);
        assert_eq!(vaults[0].uid, "vlt:merge-coll:target");

        // The legacy wrapper surfaces the same clean result.
        store
            .insert_vault(&Vault {
                uid: "vlt:merge-coll:second".to_string(),
                name: "second".to_string(),
                root_path: "/shared/merge-coll".to_string(),
                instance_id: "merge-coll-source".to_string(),
            })
            .unwrap();
        let merged = store
            .merge_instance_ids("merge-coll-source", "merge-coll-target")
            .unwrap();
        assert_eq!(merged.vaults, 1);
    }

    /// nw-264 fixture: one vault under `instance`, which is enough for the
    /// merge to have a non-empty plan and for `observed_instance_ids` to see it.
    fn seed_vault(store: &GraphStore, instance: &str, root_path: &str) {
        store
            .insert_vault(&Vault {
                uid: format!("vlt:{instance}:{}", root_path.replace('/', "-")),
                name: root_path.to_string(),
                root_path: root_path.to_string(),
                instance_id: instance.to_string(),
            })
            .unwrap();
    }

    /// nw-264. The guard nw-246 ships tells the operator to run `instance
    /// merge`. If the merge leaves the recorded identity naming the instance it
    /// just merged AWAY, the next config-less `index` adopts that name and
    /// re-forks the graph the merge healed — so the remedy the product prints
    /// undoes itself. nw-310's shipped remedy string carried a hedge saying
    /// exactly this.
    #[test]
    fn a_merge_moves_the_recorded_identity_to_the_surviving_instance() {
        let store = GraphStore::in_memory().expect("store");
        assert_eq!(store.ensure_data_instance_id("old").unwrap(), "old");
        seed_vault(&store, "old", "/repo-a");
        seed_vault(&store, "new", "/repo-b");

        store.merge_instance_ids("old", "new").unwrap();

        assert_eq!(
            store.observed_instance_ids().unwrap(),
            vec!["new".to_string()],
            "precondition: the merge itself reparented every row"
        );
        assert_eq!(
            store.data_instance_id().unwrap(),
            Some("new".to_string()),
            "the record still names the instance the merge removed; a \
             config-less `index` will adopt it and re-fork the graph"
        );
    }

    /// The guard that keeps the fix narrow. A merge between two instances,
    /// NEITHER of which is the recorded one, must leave the record untouched —
    /// the write-once discipline of `ensure_data_instance_id` still applies to
    /// everything except the merged-away name.
    #[test]
    fn a_merge_that_does_not_involve_the_recorded_instance_leaves_it_alone() {
        let store = GraphStore::in_memory().expect("store");
        store.ensure_data_instance_id("keeper").unwrap();
        seed_vault(&store, "a", "/repo-a");
        seed_vault(&store, "b", "/repo-b");

        store.merge_instance_ids("a", "b").unwrap();

        assert_eq!(
            store.data_instance_id().unwrap(),
            Some("keeper".to_string())
        );
    }

    /// Re-running an already-applied merge must converge the record too. This
    /// is the route that returns before any graph mutation, and it is the one a
    /// retry after a partial failure actually takes.
    #[test]
    fn re_running_an_applied_merge_still_converges_the_record() {
        let store = GraphStore::in_memory().expect("store");
        store.ensure_data_instance_id("old").unwrap();
        seed_vault(&store, "old", "/repo-a");
        seed_vault(&store, "new", "/repo-b");

        store.merge_instance_ids("old", "new").unwrap();
        // A second, no-op merge must be idempotent in BOTH the graph and the
        // record.
        store.merge_instance_ids("old", "new").unwrap();

        assert_eq!(store.data_instance_id().unwrap(), Some("new".to_string()));
    }

    /// The record must never claim a completion the graph does not show. Called
    /// directly, because reaching a half-merged graph through the public merge
    /// API is exactly what the merge's own classification prevents.
    #[test]
    fn the_record_refuses_to_move_while_rows_remain_under_the_source() {
        let store = GraphStore::in_memory().expect("store");
        store.ensure_data_instance_id("old").unwrap();
        seed_vault(&store, "old", "/repo-a");

        let error = store
            .rerecord_data_instance_id("old", "new")
            .expect_err("a graph still showing `old` must not be re-recorded as `new`");
        assert!(
            error.to_string().contains("merge is not complete"),
            "the refusal must say why: {error}"
        );
        assert_eq!(store.data_instance_id().unwrap(), Some("old".to_string()));
    }

    /// An empty target is refused for the same reason `ensure_data_instance_id`
    /// refuses one: an unnamed instance is not an identity.
    #[test]
    fn the_record_refuses_an_empty_surviving_instance() {
        let store = GraphStore::in_memory().expect("store");
        store.ensure_data_instance_id("old").unwrap();
        assert!(store.rerecord_data_instance_id("old", "   ").is_err());
        assert_eq!(store.data_instance_id().unwrap(), Some("old".to_string()));
    }

    #[test]
    fn project_cascade_classified_maps_every_existing_disposition() {
        let unchanged = DeleteProjectCascadeOutcome {
            project_uid: "proj:classified:unchanged".to_string(),
            project_name: None,
            disposition: ProjectMutationDisposition::ConfirmedUnchanged,
        };
        let unchanged =
            GraphStore::classify_project_cascade_result_with_liveness(Ok(unchanged), || Ok(true))
                .unwrap();
        assert_eq!(
            unchanged.disposition,
            MutationDisposition::ConfirmedNoChange
        );
        assert!(!unchanged.confirmed_changed);

        let changed = DeleteProjectCascadeOutcome {
            project_uid: "proj:classified:changed".to_string(),
            project_name: Some("Changed".to_string()),
            disposition: ProjectMutationDisposition::Changed,
        };
        let changed =
            GraphStore::classify_project_cascade_result_with_liveness(Ok(changed), || Ok(false))
                .unwrap();
        assert_eq!(changed.disposition, MutationDisposition::CommittedComplete);
        assert!(changed.confirmed_changed);

        for disposition in [
            ProjectMutationDisposition::ConfirmedUnchanged,
            ProjectMutationDisposition::ConfirmedRolledBack,
        ] {
            let error = DeleteProjectCascadeError {
                project_uid: "proj:classified:error".to_string(),
                project_name: None,
                disposition,
                primary: StoreError::Query("injected project failure".to_string()),
                rollback: None,
            };
            assert!(
                GraphStore::classify_project_cascade_result_with_liveness(Err(error), || Ok(true))
                    .is_err()
            );
        }

        let changed_error = DeleteProjectCascadeError {
            project_uid: "proj:classified:error-changed".to_string(),
            project_name: Some("Changed".to_string()),
            disposition: ProjectMutationDisposition::Changed,
            primary: StoreError::Query("lost acknowledgement".to_string()),
            rollback: None,
        };
        let changed_error =
            GraphStore::classify_project_cascade_result_with_liveness(Err(changed_error), || {
                Ok(false)
            })
            .unwrap();
        assert_eq!(
            changed_error.disposition,
            MutationDisposition::CommittedComplete
        );
        assert_eq!(changed_error.mutation_warnings.len(), 1);
    }

    #[test]
    fn project_cascade_classified_resolves_ambiguous_by_fresh_liveness() {
        let make_error = || DeleteProjectCascadeError {
            project_uid: "proj:classified:ambiguous".to_string(),
            project_name: Some("Ambiguous".to_string()),
            disposition: ProjectMutationDisposition::Ambiguous,
            primary: StoreError::Query("commit acknowledgement lost".to_string()),
            rollback: Some(StoreError::Query("rollback unavailable".to_string())),
        };

        let absent =
            GraphStore::classify_project_cascade_result_with_liveness(Err(make_error()), || {
                Ok(false)
            })
            .unwrap();
        assert_eq!(absent.disposition, MutationDisposition::CommittedComplete);
        assert!(absent.confirmed_changed);
        assert_eq!(absent.mutation_warnings.len(), 1);

        assert!(
            GraphStore::classify_project_cascade_result_with_liveness(Err(make_error()), || {
                Ok(true)
            })
            .is_err()
        );

        let failed_probe =
            GraphStore::classify_project_cascade_result_with_liveness(Err(make_error()), || {
                Err(StoreError::Query("probe unavailable".to_string()))
            })
            .unwrap();
        assert_eq!(failed_probe.disposition, MutationDisposition::Ambiguous);
        assert!(!failed_probe.confirmed_changed);
        assert!(failed_probe.primary_failure.is_some());
    }

    fn seed_project_component(store: &GraphStore) {
        for (uid, name) in [("proj:txn:parent", "Parent"), ("proj:txn:child", "Child")] {
            store
                .insert_project(&Project {
                    uid: uid.to_string(),
                    name: name.to_string(),
                    summary: None,
                    instance_id: "txn".to_string(),
                })
                .unwrap();
        }
        store
            .insert_project_component_edge("proj:txn:parent", "proj:txn:child", 1.0)
            .unwrap();
    }

    #[test]
    fn project_edge_delete_query_failure_before_mutation_preserves_edges() {
        let store = GraphStore::in_memory().unwrap();
        seed_project_component(&store);

        let error = store
            .delete_project_edges_with_types(
                "proj:txn:parent",
                &["NOT_A_PROJECT_EDGE", "PROJECT_HAS_COMPONENT"],
            )
            .unwrap_err();

        assert!(error.to_string().contains("NOT_A_PROJECT_EDGE"));
        assert_eq!(
            store
                .list_project_component_uids("proj:txn:parent")
                .unwrap(),
            vec!["proj:txn:child"]
        );
    }

    #[test]
    fn project_edge_delete_reports_confirmed_mutation_count() {
        let store = GraphStore::in_memory().unwrap();
        seed_project_component(&store);

        let deleted = store.delete_project_edges("proj:txn:parent").unwrap();

        assert_eq!(deleted, 1);
        assert!(
            store
                .list_project_component_uids("proj:txn:parent")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn project_edge_delete_mid_operation_failure_rolls_back() {
        let store = GraphStore::in_memory().unwrap();
        seed_project_component(&store);

        let error = store
            .delete_project_edges_with_types(
                "proj:txn:parent",
                &["PROJECT_HAS_COMPONENT", "NOT_A_PROJECT_EDGE"],
            )
            .unwrap_err();

        assert!(error.to_string().contains("NOT_A_PROJECT_EDGE"));
        assert_eq!(
            store
                .list_project_component_uids("proj:txn:parent")
                .unwrap(),
            vec!["proj:txn:child"],
            "the earlier edge delete must roll back with the failed transaction"
        );
    }

    #[test]
    fn project_cascade_fault_matrix_reports_transaction_disposition() {
        for (faults, expected, name_known) in [
            (
                ProjectCascadeFaults {
                    begin: true,
                    ..Default::default()
                },
                ProjectMutationDisposition::ConfirmedUnchanged,
                false,
            ),
            (
                ProjectCascadeFaults {
                    lookup: true,
                    ..Default::default()
                },
                ProjectMutationDisposition::ConfirmedUnchanged,
                false,
            ),
            (
                ProjectCascadeFaults {
                    before_mutation: true,
                    ..Default::default()
                },
                ProjectMutationDisposition::ConfirmedUnchanged,
                true,
            ),
            (
                ProjectCascadeFaults {
                    detach: true,
                    ..Default::default()
                },
                ProjectMutationDisposition::ConfirmedRolledBack,
                true,
            ),
            (
                ProjectCascadeFaults {
                    commit: true,
                    ..Default::default()
                },
                ProjectMutationDisposition::Ambiguous,
                true,
            ),
            (
                ProjectCascadeFaults {
                    detach: true,
                    rollback: true,
                    ..Default::default()
                },
                ProjectMutationDisposition::Ambiguous,
                true,
            ),
        ] {
            let store = GraphStore::in_memory().unwrap();
            seed_project_component(&store);

            let error = store
                .delete_project_cascade_with_faults("proj:txn:parent", faults)
                .unwrap_err();

            assert_eq!(error.project_uid, "proj:txn:parent");
            assert_eq!(error.disposition, expected, "{faults:?}");
            assert_eq!(error.project_name.is_some(), name_known, "{faults:?}");
            assert!(!error.primary.to_string().is_empty());
            if faults.rollback {
                assert!(
                    error.rollback.as_ref().is_some_and(|rollback| rollback
                        .to_string()
                        .to_ascii_lowercase()
                        .contains("injected")),
                    "rollback context missing: {error}"
                );
            }

            if matches!(
                expected,
                ProjectMutationDisposition::ConfirmedUnchanged
                    | ProjectMutationDisposition::ConfirmedRolledBack
            ) {
                assert!(
                    store
                        .list_projects()
                        .unwrap()
                        .iter()
                        .any(|project| project.uid == "proj:txn:parent"),
                    "confirmed failure removed the Project: {faults:?}"
                );
                assert_eq!(
                    store
                        .list_project_component_uids("proj:txn:parent")
                        .unwrap(),
                    vec!["proj:txn:child"],
                    "confirmed failure removed the edge: {faults:?}"
                );
            }
        }
    }

    #[test]
    fn project_cascade_lookup_identity_failures_are_not_reported_as_missing() {
        for (faults, expected_message) in [
            (
                ProjectCascadeFaults {
                    lookup_uid_mismatch: true,
                    ..Default::default()
                },
                "mismatch",
            ),
            (
                ProjectCascadeFaults {
                    lookup_uid_malformed: true,
                    ..Default::default()
                },
                "malformed",
            ),
        ] {
            let store = GraphStore::in_memory().unwrap();
            seed_project_component(&store);

            let error = store
                .delete_project_cascade_with_faults("proj:txn:parent", faults)
                .expect_err("an untrusted lookup identity must fail closed");

            assert_eq!(
                error.disposition,
                ProjectMutationDisposition::ConfirmedUnchanged
            );
            assert!(
                error
                    .primary
                    .to_string()
                    .to_ascii_lowercase()
                    .contains(expected_message),
                "unexpected error: {error}"
            );
            assert!(store.project_exists("proj:txn:parent").unwrap());
            assert_eq!(
                store
                    .list_project_component_uids("proj:txn:parent")
                    .unwrap(),
                vec!["proj:txn:child"]
            );
        }
    }

    #[test]
    fn incremental_project_membership_does_not_force_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("incremental.lbug");
        let store = GraphStore::open_or_create(&path).unwrap();
        let conn = store.conn().unwrap();
        conn.query("CALL auto_checkpoint=true").unwrap();
        conn.query("CALL checkpoint_threshold=1073741824").unwrap();
        conn.query(
            "CREATE (:Project {uid: 'proj:incremental'}), (:Note {uid: 'note:incremental'})",
        )
        .unwrap();
        drop(conn);
        store.checkpoint().unwrap();
        let checkpoint = std::fs::read(&path).unwrap();
        let conn = store.begin_transaction().unwrap();
        GraphStore::restore_incremental_project_note_edges_on(
            &conn,
            &[("proj:incremental", "note:incremental")],
        )
        .unwrap();
        store.commit_transaction(&conn).unwrap();
        drop(conn);
        assert!(
            std::fs::read(&path).unwrap() == checkpoint,
            "one membership must remain in the WAL, not force a full checkpoint"
        );
        let conn = store.conn().unwrap();
        let mut rows = conn.query("MATCH (:Project {uid: 'proj:incremental'})-[r:PROJECT_INCLUDES_NOTE]->(:Note {uid: 'note:incremental'}) RETURN r.confidence").unwrap();
        assert_eq!(rows.next().unwrap(), vec![lbug::Value::Float(1.0)]);
        drop(rows);
        drop(conn);
        let conn = store.begin_transaction().unwrap();
        let error = GraphStore::restore_incremental_project_note_edges_on(
            &conn,
            &[
                ("proj:incremental", "note:incremental"),
                ("proj:missing", "note:incremental"),
            ],
        )
        .unwrap_err();
        assert!(error.to_string().contains("missing endpoint"));
        store.rollback_transaction(&conn).unwrap();
        drop(conn);
        assert_eq!(
            store
                .list_project_edge_pairs("PROJECT_INCLUDES_NOTE")
                .unwrap()
                .len(),
            1,
            "a missing endpoint rolls back the earlier insertion too"
        );
        store.checkpoint().unwrap();
        assert!(
            std::fs::read(&path).unwrap() != checkpoint,
            "an explicit checkpoint still persists the membership"
        );
    }

    #[test]
    fn project_cascade_non_string_name_is_optional_metadata() {
        let store = GraphStore::in_memory().unwrap();
        seed_project_component(&store);

        let outcome = store
            .delete_project_cascade_with_faults(
                "proj:txn:parent",
                ProjectCascadeFaults {
                    lookup_name_malformed: true,
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(outcome.disposition, ProjectMutationDisposition::Changed);
        assert_eq!(outcome.project_uid, "proj:txn:parent");
        assert_eq!(outcome.project_name, None);
        assert!(!store.project_exists("proj:txn:parent").unwrap());
        assert!(
            store
                .list_project_component_uids("proj:txn:parent")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn project_cascade_deletes_null_name_project_and_incident_edges() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_note(&Note {
                uid: "note:null-project-delete".to_string(),
                vault_uid: "vlt:null-project-delete".to_string(),
                file_path: "null-project-delete.md".to_string(),
                title: "Null project delete".to_string(),
                note_kind: nestweaver_schema::NoteKind::General,
                word_count: 3,
                content_hash: "null-project-delete-hash".to_string(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        let conn = store.conn().unwrap();
        conn.query(
            "CREATE (:Project {uid: 'proj:txn:null-name', name: NULL, summary: NULL, instance_id: 'txn'})",
        )
        .unwrap();
        store
            .batch_insert_project_note_edges(&[("proj:txn:null-name", "note:null-project-delete")])
            .unwrap();
        conn.query(
            "CREATE REL TABLE FUTURE_NULL_PROJECT_EDGE(FROM Project TO Note, marker STRING)",
        )
        .unwrap();
        conn.query(
            "MATCH (p:Project {uid: 'proj:txn:null-name'}), \
             (n:Note {uid: 'note:null-project-delete'}) \
             CREATE (p)-[:FUTURE_NULL_PROJECT_EDGE {marker: 'future'}]->(n)",
        )
        .unwrap();
        assert_eq!(
            store
                .list_projects()
                .unwrap()
                .into_iter()
                .find(|project| project.uid == "proj:txn:null-name")
                .unwrap()
                .name,
            ""
        );

        let outcome = store
            .delete_project_cascade_with_outcome("proj:txn:null-name")
            .unwrap();

        assert_eq!(outcome.disposition, ProjectMutationDisposition::Changed);
        assert_eq!(outcome.project_uid, "proj:txn:null-name");
        assert_eq!(outcome.project_name, None);
        assert!(!store.project_exists("proj:txn:null-name").unwrap());
        for edge_type in ["PROJECT_INCLUDES_NOTE", "FUTURE_NULL_PROJECT_EDGE"] {
            let count = conn
                .query(&format!("MATCH ()-[r:{edge_type}]->() RETURN r"))
                .unwrap()
                .count();
            assert_eq!(count, 0, "{edge_type} survived the Project delete");
        }
    }

    #[test]
    fn missing_project_commit_failure_is_confirmed_unchanged() {
        let store = GraphStore::in_memory().unwrap();

        let error = store
            .delete_project_cascade_with_faults(
                "proj:txn:missing",
                ProjectCascadeFaults {
                    commit: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

        assert_eq!(
            error.disposition,
            ProjectMutationDisposition::ConfirmedUnchanged
        );
        assert_eq!(error.project_uid, "proj:txn:missing");
        assert_eq!(error.project_name, None);
    }

    #[test]
    fn embedding_metadata_round_trips_including_special_chars() {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::create(&dir.path().join("emb_meta.lbug")).unwrap();

        // Absent by default.
        assert_eq!(store.get_embedding_metadata().unwrap(), None);

        // Normal HuggingFace id round-trips, and the singleton is replaced on re-set.
        store
            .set_embedding_metadata("thenlper/gte-base", 768)
            .unwrap();
        assert_eq!(
            store.get_embedding_metadata().unwrap(),
            Some(("thenlper/gte-base".to_string(), 768))
        );

        // A model_id containing quotes/backslashes (e.g. a local model path) must still
        // round-trip. Naive JSON string interpolation would produce invalid JSON here, which
        // get_embedding_metadata would fail to parse → the daemon would fall back to the
        // default model and silently disable semantic search on a dimension mismatch.
        let weird = r#"/models/my "local"\model"#;
        store.set_embedding_metadata(weird, 384).unwrap();
        assert_eq!(
            store.get_embedding_metadata().unwrap(),
            Some((weird.to_string(), 384))
        );
    }

    #[test]
    fn repo_directory_provenance_rolls_back_with_publication() {
        let store = GraphStore::in_memory().unwrap();
        let uid = "repo:directory";
        {
            let tx = store.begin_transaction().unwrap();
            GraphStore::set_repo_directory_provenance_on(&tx, uid, Some("first")).unwrap();
            store.commit_transaction(&tx).unwrap();
        }
        {
            let tx = store.begin_transaction().unwrap();
            GraphStore::set_repo_directory_provenance_on(&tx, uid, Some("discarded")).unwrap();
            tx.query("ROLLBACK").unwrap();
        }
        assert_eq!(
            store.get_repo_directory_provenance(uid).unwrap().as_deref(),
            Some("first")
        );
        {
            let tx = store.begin_transaction().unwrap();
            GraphStore::set_repo_directory_provenance_on(&tx, uid, None).unwrap();
            store.commit_transaction(&tx).unwrap();
        }
        assert_eq!(store.get_repo_directory_provenance(uid).unwrap(), None);
    }

    #[test]
    fn repo_index_policy_migrates_and_changes_only_with_its_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index-policy.lbug");
        let store = GraphStore::create(&db_path).unwrap();
        let repo = "repo:quoted'\"policy";
        assert_eq!(store.get_repo_index_policy(repo).unwrap(), None);
        store
            .set_repo_index_policy(repo, "eligibility-v1:first")
            .unwrap();
        assert_eq!(store.get_repo_index_policy("repo:other").unwrap(), None);
        {
            let conn = store.begin_transaction().unwrap();
            GraphStore::set_repo_index_policy_on(&conn, repo, "eligibility-v1:discarded").unwrap();
            conn.query("ROLLBACK").unwrap();
        }
        assert_eq!(
            store.get_repo_index_policy(repo).unwrap().as_deref(),
            Some("eligibility-v1:first")
        );
        assert!(store.set_repo_index_policy(repo, "").is_err());
        assert_eq!(
            store.get_repo_index_policy(repo).unwrap().as_deref(),
            Some("eligibility-v1:first")
        );
        {
            let conn = store.begin_transaction().unwrap();
            GraphStore::set_repo_index_policy_on(&conn, repo, "eligibility-v1:changed").unwrap();
            store.commit_transaction(&conn).unwrap();
        }
        drop(store);
        let reopened = GraphStore::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_repo_index_policy(repo).unwrap().as_deref(),
            Some("eligibility-v1:changed")
        );
    }

    #[test]
    fn test_update_repo_sha_is_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_sha.lbug");
        let store = GraphStore::create(&db_path).unwrap();

        let repo = nestweaver_schema::Repo {
            uid: "repo:test".to_string(),
            url: "file:///tmp/test".to_string(),
            indexed_sha: "aaa".to_string(),
            staleness_commits_behind: 0,
            instance_id: "default".to_string(),
            name: Some("test-repo".to_string()),
            root_path: None,
        };
        store.insert_repo(&repo).unwrap();

        {
            let conn = store.conn().unwrap();
            conn.query(
                "CREATE (:File {uid: 'file:1', path: 'src/main.rs', \
                 repo_uid: 'repo:test', content_hash: 'hash1'})",
            )
            .unwrap();
            conn.query(
                "MATCH (r:Repo {uid: 'repo:test'}), (f:File {uid: 'file:1'}) \
                 CREATE (r)-[:REPO_HAS_FILE]->(f)",
            )
            .unwrap();
        }

        store.update_repo_sha("repo:test", "bbb").unwrap();

        let repos = store.list_repos(None).unwrap();
        let found = repos.iter().find(|r| r.uid == "repo:test").unwrap();
        assert_eq!(found.indexed_sha, "bbb");
        assert_eq!(found.url, "file:///tmp/test");
        assert_eq!(found.name, Some("test-repo".to_string()));

        let conn = store.conn().unwrap();
        let rows: Vec<_> = conn
            .query("MATCH (f:File {uid: 'file:1'}) RETURN f.uid")
            .unwrap()
            .collect();
        assert_eq!(rows.len(), 1);
    }

    /// Exact historical MATCH+CREATE loop from ad0619fb0e50e65253b52ea74d99f2969f65fbf2
    /// (parent of COPY migration 598d0c1787fdcbfff1738ff72f1357926fcd2f23),
    /// write.rs::batch_insert_project_symbol_edges, plus its note/component
    /// helpers. Both paths use today's pinned engine and identical synthetic-v1
    /// input on the same machine; this isolates the algorithm, not old binaries.
    #[test]
    #[ignore = "paired 139509-edge benchmark requires an isolated quiet runner"]
    fn project_materialization_paired_139509_benchmark() {
        use nestweaver_schema::{Note, NoteKind, Project};
        let projects = (0..11)
            .map(|i| Project {
                uid: format!("proj:fixture:{i}"),
                name: format!("Project {i}"),
                summary: None,
                instance_id: "fixture".into(),
            })
            .collect::<Vec<_>>();
        let symbols = (0..12_683)
            .map(|i| Symbol {
                uid: format!("sym:fixture:{i}"),
                name: format!("symbol_{i}"),
                file_path: format!("src/file_{}.rs", i / 28),
                repo_uid: "repo:fixture".into(),
                start_line: 1,
                end_line: 1,
                signature: format!("fn symbol_{i}()"),
                summary: None,
                content_hash: format!("hash-{i}"),
                ..plain_symbol(i)
            })
            .collect::<Vec<_>>();
        let notes = (0..91)
            .map(|i| Note {
                uid: format!("note:fixture:{i}"),
                vault_uid: "vault:fixture".into(),
                file_path: format!("note-{i}.md"),
                title: format!("Note {i}"),
                note_kind: NoteKind::General,
                word_count: 1,
                content_hash: format!("hash-{i}"),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .collect::<Vec<_>>();
        let planned = std::time::Instant::now();
        let symbol_edges = (0..139_509)
            .map(|i| {
                (
                    projects[i / symbols.len()].uid.clone(),
                    symbols[i % symbols.len()].uid.clone(),
                )
            })
            .collect::<Vec<_>>();
        let note_edges = notes
            .iter()
            .enumerate()
            .map(|(i, note)| (projects[i % projects.len()].uid.clone(), note.uid.clone()))
            .collect::<Vec<_>>();
        let components = (0..5)
            .map(|i| (projects[0].uid.clone(), projects[i + 1].uid.clone()))
            .collect::<Vec<_>>();
        let planning_ms = planned.elapsed().as_secs_f64() * 1000.0;
        let mut runs = Vec::new();
        // A second invocation may reverse order to disclose cache/order bias.
        let order = if std::env::var_os("NW_PROJECT_BENCH_REVERSE").is_some() {
            ["copy", "legacy"]
        } else {
            ["legacy", "copy"]
        };
        for algorithm in order {
            let scratch = tempfile::tempdir().unwrap();
            let db = scratch.path().join("materialization.lbug");
            {
                let store = GraphStore::open_or_create(&db).unwrap();
                store.batch_insert_symbols(&symbols).unwrap();
                store.batch_insert_notes(&notes).unwrap();
            }
            let started = std::time::Instant::now();
            let authority = crate::acquire_db_write_lease(&db).unwrap();
            let leased = std::time::Instant::now();
            let store = GraphStore::open_or_create_with_authority(&db, &authority).unwrap();
            let apply = std::time::Instant::now();
            if algorithm == "legacy" {
                for project in &projects {
                    store.insert_project(project).unwrap();
                }
                // Original helper obtains a connection and prepares once per
                // project, then executes one auto-committing statement per UID.
                for project in &projects {
                    let conn = store.conn().unwrap();
                    let mut stmt = conn
                        .prepare(
                            "MATCH (p:Project {uid: $pid}), (s:Symbol {uid: $sid}) \
                         CREATE (p)-[:PROJECT_INCLUDES_SYMBOL {confidence: $conf}]->(s)",
                        )
                        .unwrap();
                    for (_, symbol_uid) in symbol_edges.iter().filter(|edge| edge.0 == project.uid)
                    {
                        conn.execute(
                            &mut stmt,
                            vec![
                                ("pid", lbug::Value::String(project.uid.clone())),
                                ("sid", lbug::Value::String(symbol_uid.clone())),
                                ("conf", lbug::Value::Double(1.0)),
                            ],
                        )
                        .unwrap();
                    }
                }
                {
                    let conn = store.conn().unwrap();
                    let mut stmt = conn
                        .prepare(
                            "MATCH (p:Project {uid: $pid}), (n:Note {uid: $nid}) \
                         CREATE (p)-[:PROJECT_INCLUDES_NOTE {confidence: 1.0}]->(n)",
                        )
                        .unwrap();
                    for (project_uid, note_uid) in &note_edges {
                        conn.execute(
                            &mut stmt,
                            vec![
                                ("pid", lbug::Value::String(project_uid.clone())),
                                ("nid", lbug::Value::String(note_uid.clone())),
                            ],
                        )
                        .unwrap();
                    }
                }
                for (parent, child) in &components {
                    store
                        .insert_project_component_edge(parent, child, 1.0)
                        .unwrap();
                }
            } else {
                store
                    .replace_materialized_projects(
                        &projects,
                        &note_edges,
                        &symbol_edges,
                        &components,
                        &[],
                    )
                    .unwrap();
            }
            let apply_ms = apply.elapsed().as_secs_f64() * 1000.0;
            let mut observed = 0;
            for project in &projects {
                observed += store.list_project_symbol_uids(&project.uid).unwrap().len();
            }
            assert_eq!(observed, 139_509);
            assert_eq!(
                store
                    .list_project_edge_pairs("PROJECT_INCLUDES_NOTE")
                    .unwrap(),
                note_edges.iter().cloned().collect()
            );
            assert_eq!(
                store
                    .list_project_edge_pairs("PROJECT_HAS_COMPONENT")
                    .unwrap(),
                components.iter().cloned().collect()
            );
            drop(store);
            let write_lease_ms = leased.elapsed().as_secs_f64() * 1000.0;
            drop(authority);
            let total_ms = started.elapsed().as_secs_f64() * 1000.0 + planning_ms;
            let report = serde_json::json!({"algorithm":algorithm, "planning_ms":planning_ms,
                "apply_including_commit_ms":apply_ms,"write_lease_ms":write_lease_ms,"total_ms":total_ms});
            eprintln!("PROJECT_MATERIALIZATION_RUN {report}");
            runs.push(report);
        }
        let legacy = runs
            .iter()
            .find(|run| run["algorithm"] == "legacy")
            .unwrap();
        let copy = runs.iter().find(|run| run["algorithm"] == "copy").unwrap();
        let speedup = legacy["apply_including_commit_ms"].as_f64().unwrap()
            / copy["apply_including_commit_ms"].as_f64().unwrap();
        eprintln!(
            "PROJECT_MATERIALIZATION_PAIRED {}",
            serde_json::json!({
            "fixture":"synthetic-project-materialization-v1", "symbol_edges":139509,
            "legacy_source":"ad0619fb0e50e65253b52ea74d99f2969f65fbf2", "runs":runs,
            "same_machine":true, "historical_dataset":false,"speedup":speedup})
        );
        assert!(
            speedup >= 10.0,
            "COPY speedup {speedup:.2}x is below 10x target"
        );
        assert!(
            copy["write_lease_ms"].as_f64().unwrap() < 120_000.0,
            "COPY exclusive phase exceeds two minutes"
        );
    }

    #[test]
    fn project_copy_over_256_quoted_endpoints_preserves_direction_and_confidence() {
        let store = GraphStore::in_memory().unwrap();
        let project = nestweaver_schema::Project {
            uid: "proj:test,\"quoted\"".into(),
            name: "quoted".into(),
            summary: None,
            instance_id: "test".into(),
        };
        store.insert_project(&project).unwrap();
        let plain_project = nestweaver_schema::Project {
            uid: "proj:test:plain".into(),
            ..project.clone()
        };
        store.insert_project(&plain_project).unwrap();
        let symbols = (0..300)
            .map(|i| Symbol {
                uid: if i < DIALECT_SAMPLE_ROWS {
                    format!("sym:plain:{i}")
                } else {
                    format!("sym:{i},\"quoted\"")
                },
                ..plain_symbol(i)
            })
            .collect::<Vec<_>>();
        // Parameterized seeds isolate relationship COPY from node COPY.
        for symbol in &symbols {
            store.insert_symbol(symbol).unwrap();
        }
        let uids = symbols
            .iter()
            .map(|symbol| symbol.uid.clone())
            .collect::<Vec<_>>();
        let edges = uids
            .iter()
            .enumerate()
            .map(|(i, uid)| {
                (
                    if i < DIALECT_SAMPLE_ROWS {
                        plain_project.uid.clone()
                    } else {
                        project.uid.clone()
                    },
                    uid.clone(),
                )
            })
            .collect::<Vec<_>>();
        let fixture = tempfile::tempdir().unwrap();
        let csv = fixture.path().join("quoted.csv");
        write_project_edge_csv(&edges, 0.375, &csv).unwrap();
        assert_fixture_shape(&csv);
        let conn = store.conn().unwrap();
        GraphStore::copy_project_edges_on(&conn, "PROJECT_INCLUDES_SYMBOL", &edges, 0.375).unwrap();
        let rows = conn.query("MATCH (p:Project)-[r:PROJECT_INCLUDES_SYMBOL]->(s:Symbol) RETURN p.uid, s.uid, r.confidence")
            .unwrap().collect::<Vec<_>>();
        assert_eq!(rows.len(), 300);
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            let lbug::Value::String(source) = &row[0] else {
                panic!("missing project UID")
            };
            let lbug::Value::String(target) = &row[1] else {
                panic!("missing symbol UID")
            };
            assert!(
                edges.contains(&(source.clone(), target.clone())),
                "COPY changed endpoint direction"
            );
            let lbug::Value::String(uid) = &row[1] else {
                panic!("missing symbol UID")
            };
            assert!(seen.insert(uid.clone()));
            match row[2] {
                lbug::Value::Double(confidence) => assert!((confidence - 0.375).abs() < 1e-6),
                lbug::Value::Float(confidence) => assert!((confidence - 0.375).abs() < 1e-6),
                ref other => panic!("unexpected confidence: {other:?}"),
            }
        }
        assert_eq!(seen, uids.into_iter().collect());
    }

    #[test]
    fn add_project_note_memberships_is_idempotent_and_reports_only_missing() {
        use nestweaver_schema::{Note, NoteKind, Project};

        let store = GraphStore::in_memory().unwrap();
        store
            .insert_project(&Project {
                uid: "proj:p".into(),
                name: "p".into(),
                summary: None,
                instance_id: "test".into(),
            })
            .unwrap();
        for uid in ["note:a", "note:b"] {
            store
                .insert_note(&Note {
                    uid: uid.into(),
                    vault_uid: "vault:test".into(),
                    file_path: format!("{uid}.md"),
                    title: uid.into(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: uid.into(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }
        let desired = vec![
            ("proj:p".to_string(), "note:a".to_string()),
            ("proj:p".to_string(), "note:b".to_string()),
        ];
        assert_eq!(
            store.missing_project_note_memberships(&desired).unwrap(),
            desired
        );
        assert_eq!(store.add_project_note_memberships(&desired).unwrap(), 2);
        assert!(
            store
                .missing_project_note_memberships(&desired)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.add_project_note_memberships(&desired).unwrap(), 0);
    }

    #[test]
    fn materialized_project_replacement_bulk_loads_every_relationship_kind() {
        use nestweaver_schema::{Note, NoteKind, Project};

        let store = GraphStore::in_memory().unwrap();
        let projects = vec![
            Project {
                uid: "proj:test:parent".to_string(),
                name: "parent".to_string(),
                summary: Some("new parent".to_string()),
                instance_id: "test".to_string(),
            },
            Project {
                uid: "proj:test:child".to_string(),
                name: "child".to_string(),
                summary: None,
                instance_id: "test".to_string(),
            },
        ];
        store
            .insert_note(&Note {
                uid: "note:project-bulk".to_string(),
                vault_uid: "vault:test".to_string(),
                file_path: "Projects/parent.md".to_string(),
                title: "Parent".to_string(),
                note_kind: NoteKind::General,
                word_count: 1,
                content_hash: "note-hash".to_string(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        let symbol_uid = "sym:project-bulk".to_string();
        store
            .insert_symbol(&Symbol {
                uid: symbol_uid.clone(),
                name: "project_bulk".to_string(),
                kind: nestweaver_schema::SymbolKind::Function,
                repo_uid: "repo:project-bulk".to_string(),
                file_path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 1,
                signature: "fn project_bulk()".to_string(),
                summary: None,
                content_hash: "symbol-hash".to_string(),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: nestweaver_schema::Visibility::Public,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            })
            .unwrap();

        store
            .replace_materialized_projects(
                &projects,
                &[(
                    "proj:test:parent".to_string(),
                    "note:project-bulk".to_string(),
                )],
                &[("proj:test:parent".to_string(), symbol_uid)],
                &[(
                    "proj:test:parent".to_string(),
                    "proj:test:child".to_string(),
                )],
                &[(
                    "proj:test:child".to_string(),
                    "proj:test:parent".to_string(),
                )],
            )
            .unwrap();

        assert_eq!(
            store.list_project_note_uids("proj:test:parent").unwrap(),
            vec!["note:project-bulk".to_string()]
        );
        assert_eq!(
            store
                .list_project_component_uids("proj:test:parent")
                .unwrap(),
            vec!["proj:test:child".to_string()]
        );
        let conn = store.conn().unwrap();
        for relationship in ["PROJECT_INCLUDES_SYMBOL", "PROJECT_HAS_PARENT"] {
            let count = conn
                .query(&format!("MATCH ()-[r:{relationship}]->() RETURN count(r)"))
                .unwrap()
                .filter_map(|row| match row.first() {
                    Some(lbug::Value::Int64(value)) => Some(*value),
                    _ => None,
                })
                .next()
                .unwrap_or_default();
            assert_eq!(count, 1, "{relationship} bulk COPY lost an edge");
        }
    }

    #[test]
    fn materialized_project_replacement_distinguishes_change_from_exact_noop() {
        use nestweaver_schema::Project;

        let store = GraphStore::in_memory().unwrap();
        let project = Project {
            uid: "proj:test:stable".to_string(),
            name: "stable".to_string(),
            summary: Some("same summary".to_string()),
            instance_id: "test".to_string(),
        };

        let changed = store
            .replace_materialized_projects(std::slice::from_ref(&project), &[], &[], &[], &[])
            .unwrap();
        assert_eq!(changed.disposition, ProjectMutationDisposition::Changed);

        let unchanged = store
            .replace_materialized_projects(std::slice::from_ref(&project), &[], &[], &[], &[])
            .unwrap();
        assert_eq!(
            unchanged.disposition,
            ProjectMutationDisposition::ConfirmedUnchanged
        );

        let mut revised = project;
        revised.summary = Some("revised summary".to_string());
        let revised = store
            .replace_materialized_projects(std::slice::from_ref(&revised), &[], &[], &[], &[])
            .unwrap();
        assert_eq!(revised.disposition, ProjectMutationDisposition::Changed);
    }

    #[test]
    fn implicit_project_replacement_preserves_configured_non_note_topology() {
        use nestweaver_schema::{Note, NoteKind, Project, Symbol, SymbolKind, Visibility};

        let store = GraphStore::in_memory().unwrap();
        let detected = Project {
            uid: "proj:test:implicit".to_string(),
            name: "implicit".to_string(),
            summary: None,
            instance_id: "test".to_string(),
        };
        let implicit = Project {
            uid: detected.uid.clone(),
            name: "Configured display name".to_string(),
            summary: Some("Configured summary".to_string()),
            instance_id: "configured-instance".to_string(),
        };
        let related = Project {
            uid: "proj:test:related".to_string(),
            name: "related".to_string(),
            summary: None,
            instance_id: "test".to_string(),
        };
        store.insert_project(&implicit).unwrap();
        store.insert_project(&related).unwrap();
        for (uid, title) in [("note:old", "Old"), ("note:new", "New")] {
            store
                .insert_note(&Note {
                    uid: uid.to_string(),
                    vault_uid: "vault:test".to_string(),
                    file_path: format!("Workspaces/implicit/{title}.md"),
                    title: title.to_string(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: title.to_lowercase(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
        }
        let symbol_uid = "sym:test:configured".to_string();
        store
            .insert_symbol(&Symbol {
                uid: symbol_uid.clone(),
                name: "configured".to_string(),
                kind: SymbolKind::Function,
                repo_uid: "repo:test".to_string(),
                file_path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 1,
                signature: "fn configured()".to_string(),
                summary: None,
                content_hash: "configured".to_string(),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: Visibility::Public,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            })
            .unwrap();
        store
            .batch_insert_project_note_edges(&[(&implicit.uid, "note:old")])
            .unwrap();
        store
            .batch_insert_project_symbol_edges(
                &implicit.uid,
                std::slice::from_ref(&symbol_uid),
                1.0,
            )
            .unwrap();
        store
            .insert_project_component_edge(&implicit.uid, &related.uid, 1.0)
            .unwrap();
        store
            .insert_project_parent_edge(&implicit.uid, &related.uid, 1.0)
            .unwrap();

        let changed = store
            .replace_implicit_project_note_memberships(
                std::slice::from_ref(&detected),
                &[(implicit.uid.clone(), "note:new".to_string())],
            )
            .unwrap();
        assert_eq!(changed.disposition, ProjectMutationDisposition::Changed);
        assert_eq!(
            store.list_project_note_uids(&implicit.uid).unwrap(),
            vec!["note:new".to_string()]
        );
        assert_eq!(
            store.list_project_symbol_uids(&implicit.uid).unwrap(),
            vec![symbol_uid]
        );
        assert_eq!(
            store.list_project_component_uids(&implicit.uid).unwrap(),
            vec![related.uid.clone()]
        );
        let conn = store.conn().unwrap();
        assert_eq!(
            conn.query(
                "MATCH (p:Project {uid: 'proj:test:implicit'})-[:PROJECT_HAS_PARENT]->\
                 (q:Project {uid: 'proj:test:related'}) RETURN q.uid"
            )
            .unwrap()
            .count(),
            1,
            "implicit note discovery must preserve the configured parent relationship"
        );
        let preserved = store
            .list_projects()
            .unwrap()
            .into_iter()
            .find(|project| project.uid == implicit.uid)
            .unwrap();
        assert_eq!(preserved.name, implicit.name);
        assert_eq!(preserved.summary, implicit.summary);
        assert_eq!(preserved.instance_id, implicit.instance_id);

        let unchanged = store
            .replace_implicit_project_note_memberships(
                std::slice::from_ref(&detected),
                &[(implicit.uid.clone(), "note:new".to_string())],
            )
            .unwrap();
        assert_eq!(
            unchanged.disposition,
            ProjectMutationDisposition::ConfirmedUnchanged
        );
    }

    #[test]
    fn shared_project_wiki_note_replacement_is_atomic_and_exact_noop() {
        use nestweaver_schema::{Heading, Note, NoteKind, Project, Section};

        let store = GraphStore::in_memory().unwrap();
        let project = Project {
            uid: "proj:test:wiki".to_string(),
            name: "wiki".to_string(),
            summary: None,
            instance_id: "test".to_string(),
        };
        store.insert_project(&project).unwrap();
        let peer = Project {
            uid: "proj:test:wiki-peer".to_string(),
            name: "wiki-peer".to_string(),
            summary: None,
            instance_id: "test".to_string(),
        };
        store.insert_project(&peer).unwrap();
        let project_uids = vec![project.uid.clone(), peer.uid.clone()];
        let note = Note {
            uid: "note:wiki:test".to_string(),
            vault_uid: "wiki:test".to_string(),
            file_path: "get_page/Test".to_string(),
            title: "Test".to_string(),
            note_kind: NoteKind::General,
            word_count: 2,
            content_hash: "wiki-note-hash".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        let heading = Heading {
            uid: "heading:wiki:test".to_string(),
            note_uid: note.uid.clone(),
            level: 1,
            text: "Test".to_string(),
            slug: "test".to_string(),
            start_line: 1,
            end_line: 2,
            content_hash: "heading-hash".to_string(),
            embedding: None,
        };
        let section = Section {
            uid: "section:wiki:test".to_string(),
            note_uid: note.uid.clone(),
            heading_uid: Some(heading.uid.clone()),
            start_line: 1,
            end_line: 2,
            text_hash: "section-hash".to_string(),
            text_content: "# Test".to_string(),
            word_count: 2,
            pagerank_score: None,
        };

        let changed = store
            .replace_project_wiki_note_memberships(
                &project_uids,
                &note,
                std::slice::from_ref(&heading),
                std::slice::from_ref(&section),
            )
            .unwrap();
        assert_eq!(changed.disposition, ProjectMutationDisposition::Changed);
        assert_eq!(
            store.list_project_note_uids(&project.uid).unwrap(),
            vec![note.uid.clone()]
        );
        assert_eq!(
            store.list_project_note_uids(&peer.uid).unwrap(),
            vec![note.uid.clone()],
            "one shared wiki Note must retain every configured Project membership"
        );
        assert_eq!(
            store
                .list_notes(None)
                .unwrap()
                .into_iter()
                .filter(|candidate| candidate.uid == note.uid)
                .count(),
            1,
            "shared membership must not duplicate the wiki Note"
        );

        let unchanged = store
            .replace_project_wiki_note_memberships(
                &project_uids,
                &note,
                std::slice::from_ref(&heading),
                std::slice::from_ref(&section),
            )
            .unwrap();
        assert_eq!(
            unchanged.disposition,
            ProjectMutationDisposition::ConfirmedUnchanged
        );

        let invalid_section = Section {
            heading_uid: Some("heading:missing".to_string()),
            text_content: "replacement that must not publish".to_string(),
            ..section
        };
        assert!(
            store
                .replace_project_wiki_note_memberships(
                    &project_uids,
                    &note,
                    std::slice::from_ref(&heading),
                    std::slice::from_ref(&invalid_section),
                )
                .is_err()
        );
        assert_eq!(
            store.lookup_note(&note.uid).unwrap().content_hash,
            note.content_hash
        );
        assert_eq!(
            store
                .list_all_sections()
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.uid == "section:wiki:test")
                .unwrap()
                .text_content,
            "# Test",
            "invalid replacement input must leave the complete incumbent topology"
        );
    }

    #[test]
    fn disk_backed_project_copy_failure_matrix_restores_previous_graph() {
        use nestweaver_schema::{Note, NoteKind, Project};

        for failure_table in [
            "PROJECT_INCLUDES_NOTE",
            "PROJECT_INCLUDES_SYMBOL",
            "PROJECT_HAS_COMPONENT",
            "PROJECT_HAS_PARENT",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("project-rollback.lbug");
            let store = GraphStore::open_or_create(&db_path).unwrap();
            let old = Project {
                uid: "proj:test:stable".to_string(),
                name: "stable".to_string(),
                summary: Some("old summary".to_string()),
                instance_id: "test".to_string(),
            };
            store.insert_project(&old).unwrap();
            store
                .insert_note(&Note {
                    uid: "note:stable".to_string(),
                    vault_uid: "vault:test".to_string(),
                    file_path: "stable.md".to_string(),
                    title: "Stable".to_string(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "stable".to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
            store
                .insert_note(&Note {
                    uid: "note:new".to_string(),
                    vault_uid: "vault:test".to_string(),
                    file_path: "new.md".to_string(),
                    title: "New".to_string(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "new".to_string(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
            let symbol_uid = "sym:project-rollback".to_string();
            store
                .insert_symbol(&Symbol {
                    uid: symbol_uid.clone(),
                    name: "project_rollback".to_string(),
                    kind: nestweaver_schema::SymbolKind::Function,
                    repo_uid: "repo:project-rollback".to_string(),
                    file_path: "src/lib.rs".to_string(),
                    start_line: 1,
                    end_line: 1,
                    signature: "fn project_rollback()".to_string(),
                    summary: None,
                    content_hash: "symbol-hash".to_string(),
                    embedding: None,
                    pagerank_score: None,
                    is_entry_point: false,
                    entry_point_kind: None,
                    visibility: nestweaver_schema::Visibility::Public,
                    type_info: None,
                    framework_hint: None,
                    canonical_id: None,
                })
                .unwrap();
            store
                .batch_insert_project_note_edges(&[("proj:test:stable", "note:stable")])
                .unwrap();

            let child = Project {
                uid: "proj:test:child".into(),
                name: "child".into(),
                ..old.clone()
            };
            store.insert_project(&child).unwrap();
            store
                .batch_insert_project_symbol_edges(&old.uid, std::slice::from_ref(&symbol_uid), 1.0)
                .unwrap();
            store
                .insert_project_component_edge(&old.uid, &child.uid, 1.0)
                .unwrap();
            store
                .insert_project_parent_edge(&child.uid, &old.uid, 1.0)
                .unwrap();
            let tables = [
                "PROJECT_INCLUDES_NOTE",
                "PROJECT_INCLUDES_SYMBOL",
                "PROJECT_HAS_COMPONENT",
                "PROJECT_HAS_PARENT",
            ];
            let before = tables.map(|table| store.list_project_edge_pairs(table).unwrap());
            let mut replacement = old.clone();
            replacement.summary = Some("new summary".to_string());
            let missing = "missing-endpoint".to_string();
            let note_target = if failure_table == tables[0] {
                missing.clone()
            } else {
                "note:new".into()
            };
            let symbol_target = if failure_table == tables[1] {
                missing.clone()
            } else {
                symbol_uid
            };
            let component_target = if failure_table == tables[2] {
                missing.clone()
            } else {
                child.uid.clone()
            };
            let parent_target = if failure_table == tables[3] {
                missing
            } else {
                child.uid.clone()
            };
            let result = store.replace_materialized_projects_transaction(
                &[replacement],
                &[(old.uid.clone(), note_target)],
                &[(child.uid.clone(), symbol_target)],
                &[(child.uid.clone(), component_target)],
                &[(old.uid.clone(), parent_target)],
                &[],
                true,
            );
            let error = result.expect_err("the selected relationship insertion must fail");
            assert_eq!(
                error.disposition,
                ProjectMutationDisposition::ConfirmedRolledBack,
                "{failure_table}: successful snapshot restoration must be exposed to publication callers: {error}"
            );
            assert!(error.to_string().contains(failure_table));
            assert!(
                !error.to_string().contains("rollback failed"),
                "automatic rollback should not be misreported: {error}"
            );
            drop(store);

            let reopened = GraphStore::open_or_create(&db_path).unwrap();
            for (table, expected) in tables.into_iter().zip(before) {
                assert_eq!(
                    reopened.list_project_edge_pairs(table).unwrap(),
                    expected,
                    "{failure_table}: {table}"
                );
            }
            assert_eq!(reopened.list_projects().unwrap().len(), 2);
            let restored = reopened
                .list_projects()
                .unwrap()
                .into_iter()
                .find(|project| project.uid == old.uid)
                .expect("rollback must restore the previous Project node");
            assert_eq!(restored.summary, old.summary);
            assert_eq!(
                reopened.list_project_note_uids(&old.uid).unwrap(),
                vec!["note:stable".to_string()],
                "disk-backed rollback must restore previous membership and remove partial replacement"
            );
        }
    }

    #[test]
    fn undeclared_project_endpoint_fails_before_materialization_mutates() {
        use nestweaver_schema::{Note, NoteKind, Project};

        let store = GraphStore::in_memory().unwrap();
        let project = Project {
            uid: "proj:test:stable".to_string(),
            name: "stable".to_string(),
            summary: Some("old summary".to_string()),
            instance_id: "test".to_string(),
        };
        store.insert_project(&project).unwrap();
        store
            .insert_note(&Note {
                uid: "note:stable".to_string(),
                vault_uid: "vault:test".to_string(),
                file_path: "stable.md".to_string(),
                title: "Stable".to_string(),
                note_kind: NoteKind::General,
                word_count: 1,
                content_hash: "stable".to_string(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        store
            .batch_insert_project_note_edges(&[("proj:test:stable", "note:stable")])
            .unwrap();

        let error = store
            .replace_materialized_projects(
                std::slice::from_ref(&project),
                &[],
                &[],
                &[(project.uid.clone(), "proj:test:not-configured".to_string())],
                &[],
            )
            .unwrap_err();
        assert_eq!(
            error.disposition,
            ProjectMutationDisposition::ConfirmedUnchanged
        );
        assert!(error.to_string().contains("is not configured"));
        assert_eq!(
            store.list_project_note_uids(&project.uid).unwrap(),
            vec!["note:stable".to_string()]
        );
    }

    #[test]
    fn duplicate_repo_input_fails_before_previous_graph_is_deleted() {
        use nestweaver_schema::{File, Repo, Service, SymbolKind, Visibility};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("repo-rollback.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let repo_uid = "repo:test:rollback";
        store
            .insert_repo(&Repo {
                uid: repo_uid.to_string(),
                url: "file:///repo-rollback".to_string(),
                indexed_sha: "old".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: Some("rollback".to_string()),
                root_path: Some("/repo-rollback".to_string()),
            })
            .unwrap();
        let old_file = File {
            uid: "file:repo-rollback:old".to_string(),
            path: "src/old.rs".to_string(),
            repo_uid: repo_uid.to_string(),
            content_hash: "old-file".to_string(),
        };
        let old_symbol = Symbol {
            uid: "sym:repo-rollback:old".to_string(),
            name: "old_symbol".to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: old_file.path.clone(),
            start_line: 1,
            end_line: 1,
            signature: "fn old_symbol()".to_string(),
            summary: None,
            content_hash: "old-symbol".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        store
            .bulk_index_write(
                std::slice::from_ref(&old_file),
                std::slice::from_ref(&old_symbol),
                &[(repo_uid, old_file.uid.as_str())],
                &[(old_file.uid.as_str(), old_symbol.uid.as_str())],
                &[],
                &[],
            )
            .unwrap();

        let new_file = File {
            uid: "file:repo-rollback:new".to_string(),
            path: "src/new.rs".to_string(),
            repo_uid: repo_uid.to_string(),
            content_hash: "new-file".to_string(),
        };
        let new_symbol = Symbol {
            uid: "sym:repo-rollback:new".to_string(),
            name: "new_symbol".to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: new_file.path.clone(),
            start_line: 1,
            end_line: 1,
            signature: "fn new_symbol()".to_string(),
            summary: None,
            content_hash: "new-symbol".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let duplicate_service = Service {
            uid: "svc:repo-rollback:duplicate".to_string(),
            name: "duplicate".to_string(),
            repo_uid: repo_uid.to_string(),
            summary: None,
            summary_hash: None,
            embedding: None,
        };
        let result = store.bulk_reindex_write(
            repo_uid,
            std::slice::from_ref(&new_file),
            std::slice::from_ref(&new_symbol),
            &[(repo_uid, new_file.uid.as_str())],
            &[(new_file.uid.as_str(), new_symbol.uid.as_str())],
            &[duplicate_service.clone(), duplicate_service],
            &[],
            &[],
        );
        let error = result.expect_err("duplicate Service uid must fail preflight");
        assert!(error.to_string().contains("duplicate Service uid"));
        drop(store);

        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        let conn = reopened.conn().unwrap();
        let count = conn
            .query(&format!(
                "MATCH (f:File {{uid: '{}'}})-[:FILE_HAS_SYMBOL]->\
                 (s:Symbol {{uid: '{}'}}) RETURN count(s)",
                old_file.uid, old_symbol.uid
            ))
            .unwrap()
            .filter_map(|row| match row.first() {
                Some(lbug::Value::Int64(value)) => Some(*value),
                _ => None,
            })
            .next()
            .unwrap_or_default();
        assert_eq!(count, 1, "failed repo reindex must preserve the old graph");
    }

    #[test]
    fn bulk_reindex_write_commits_calls_with_replacement_symbols() {
        use nestweaver_schema::{EdgeType, File, Repo, ResolvedEdge, SymbolKind, Visibility};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("repo-calls.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let repo_uid = "repo:test:calls";
        store
            .insert_repo(&Repo {
                uid: repo_uid.to_string(),
                url: "file:///repo-calls".to_string(),
                indexed_sha: "old".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: Some("calls".to_string()),
                root_path: Some("/repo-calls".to_string()),
            })
            .unwrap();
        let file = File {
            uid: "file:repo-calls:main".to_string(),
            path: "main.js".to_string(),
            repo_uid: repo_uid.to_string(),
            content_hash: "v1".to_string(),
        };
        let caller = Symbol {
            uid: "sym:repo-calls:caller".to_string(),
            name: "caller".to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: file.path.clone(),
            start_line: 1,
            end_line: 1,
            signature: "function caller()".to_string(),
            summary: None,
            content_hash: "caller".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        let target = Symbol {
            uid: "sym:repo-calls:target".to_string(),
            name: "target".to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: file.path.clone(),
            start_line: 2,
            end_line: 2,
            signature: "function target()".to_string(),
            summary: None,
            content_hash: "target".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        store
            .bulk_index_write(
                std::slice::from_ref(&file),
                &[caller.clone(), target.clone()],
                &[(repo_uid, file.uid.as_str())],
                &[
                    (file.uid.as_str(), caller.uid.as_str()),
                    (file.uid.as_str(), target.uid.as_str()),
                ],
                &[],
                &[],
            )
            .unwrap();

        let calls = ResolvedEdge {
            source_uid: caller.uid.clone(),
            target_uid: target.uid.clone(),
            edge_type: EdgeType::Calls,
            confidence: 1.0,
            link_type: None,
            evidence: Vec::new(),
        };
        store
            .bulk_reindex_write(
                repo_uid,
                std::slice::from_ref(&file),
                &[caller.clone(), target.clone()],
                &[(repo_uid, file.uid.as_str())],
                &[
                    (file.uid.as_str(), caller.uid.as_str()),
                    (file.uid.as_str(), target.uid.as_str()),
                ],
                &[],
                &[],
                std::slice::from_ref(&calls),
            )
            .unwrap();

        let callers = store.callers_of(&target.uid).unwrap();
        assert_eq!(
            callers
                .iter()
                .map(|symbol| symbol.uid.as_str())
                .collect::<Vec<_>>(),
            vec![caller.uid.as_str()],
            "replacement CALLS must commit in the same transaction as symbols"
        );
    }

    #[test]
    fn malformed_vault_replacement_fails_before_previous_graph_is_deleted() {
        use nestweaver_schema::{Note, NoteKind, Vault};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("vault-preflight.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let vault = Vault {
            uid: "vault:test:preflight".to_string(),
            name: "preflight".to_string(),
            root_path: "/vault-preflight".to_string(),
            instance_id: "test".to_string(),
        };
        let old_note = Note {
            uid: "note:vault-preflight:old".to_string(),
            vault_uid: vault.uid.clone(),
            file_path: "old.md".to_string(),
            title: "Old".to_string(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: "old".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_vault(&vault).unwrap();
        store.insert_note(&old_note).unwrap();
        store
            .insert_vault_note_edge(&vault.uid, &old_note.uid)
            .unwrap();

        let mut replacement = old_note.clone();
        replacement.title = "Replacement".to_string();
        let error = store
            .bulk_vault_reindex_write(
                &vault,
                true,
                &[replacement.clone(), replacement],
                &[],
                &[],
                &[(vault.uid.as_str(), old_note.uid.as_str())],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
            )
            .unwrap_err();
        assert!(error.to_string().contains("duplicate Note uid"));
        drop(store);

        let reopened = GraphStore::open_or_create(&db_path).unwrap();
        let conn = reopened.conn().unwrap();
        let count = conn
            .query(&format!(
                "MATCH (v:Vault {{uid: '{}'}})-[:VAULT_HAS_NOTE]->\
                 (n:Note {{uid: '{}'}}) RETURN count(n)",
                vault.uid, old_note.uid
            ))
            .unwrap()
            .filter_map(|row| match row.first() {
                Some(lbug::Value::Int64(value)) => Some(*value),
                _ => None,
            })
            .next()
            .unwrap_or_default();
        assert_eq!(count, 1, "vault preflight failure must preserve old graph");
    }
}

/// nw-217 A1: a plain index write must invalidate the regex scope.
///
/// `bulk_reindex_write` marked the scope dirty; `bulk_index_write` — its
/// sibling, reached by an ordinary `nestweaver index` — never did. The regex
/// scope stayed acknowledged at its old epoch, so `regex_search` kept serving
/// the PREVIOUS candidate set: missing every new symbol, and returning text
/// from code that had been deleted, until someone ran `index --force`.
#[cfg(test)]
mod regex_scope_invalidation_tests {
    use super::*;
    use nestweaver_schema::{File, Repo, Symbol, SymbolKind, Visibility};

    fn store_with_repo(dir: &std::path::Path, repo_uid: &str) -> GraphStore {
        let store = GraphStore::open_or_create(&dir.join("regex-scope.lbug")).unwrap();
        store
            .insert_repo(&Repo {
                uid: repo_uid.to_string(),
                url: "file:///regex-scope".to_string(),
                indexed_sha: "sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: Some("regex-scope".to_string()),
                root_path: Some("/regex-scope".to_string()),
            })
            .unwrap();
        store
    }

    fn one_file_and_symbol(repo_uid: &str, tag: &str) -> (File, Symbol) {
        let file = File {
            uid: format!("file:{repo_uid}:{tag}"),
            path: format!("src/{tag}.rs"),
            repo_uid: repo_uid.to_string(),
            content_hash: tag.to_string(),
        };
        let symbol = Symbol {
            uid: format!("sym:{repo_uid}:{tag}"),
            name: format!("fn_{tag}"),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: file.path.clone(),
            start_line: 1,
            end_line: 2,
            signature: String::new(),
            summary: None,
            content_hash: tag.to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        };
        (file, symbol)
    }

    #[test]
    fn a_plain_index_write_leaves_the_regex_scope_pending() {
        let dir = tempfile::tempdir().unwrap();
        let repo_uid = "repo:test:regex-scope";
        let store = store_with_repo(dir.path(), repo_uid);
        let (file, symbol) = one_file_and_symbol(repo_uid, "alpha");

        store
            .bulk_index_write(
                std::slice::from_ref(&file),
                std::slice::from_ref(&symbol),
                &[(repo_uid, file.uid.as_str())],
                &[(file.uid.as_str(), symbol.uid.as_str())],
                &[],
                &[],
            )
            .unwrap();

        assert_eq!(
            store.pending_regex_scope_count().unwrap(),
            1,
            "the write changed the graph, so regex_search's candidate set is \
             stale and the scope must be queued for rebuild — otherwise \
             regex_search serves deleted code until `index --force`"
        );
    }

    /// The counterweight. A write that touches NO repo must not queue anything,
    /// or every no-op write would schedule a needless regex rebuild — and a fix
    /// that marked unconditionally would pass the test above.
    #[test]
    fn an_empty_write_queues_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let repo_uid = "repo:test:regex-scope";
        let store = store_with_repo(dir.path(), repo_uid);

        store
            .bulk_index_write(&[], &[], &[], &[], &[], &[])
            .unwrap();

        assert_eq!(store.pending_regex_scope_count().unwrap(), 0);
    }

    /// Deduplicated: a repo with many symbols is one scope, marked once. Two
    /// repos in one write are two scopes.
    #[test]
    fn each_touched_repo_is_queued_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let repo_uid = "repo:test:regex-scope";
        let store = store_with_repo(dir.path(), repo_uid);
        let (file_a, symbol_a) = one_file_and_symbol(repo_uid, "alpha");
        let (file_b, symbol_b) = one_file_and_symbol(repo_uid, "beta");

        store
            .bulk_index_write(
                &[file_a.clone(), file_b.clone()],
                &[symbol_a.clone(), symbol_b.clone()],
                &[
                    (repo_uid, file_a.uid.as_str()),
                    (repo_uid, file_b.uid.as_str()),
                ],
                &[
                    (file_a.uid.as_str(), symbol_a.uid.as_str()),
                    (file_b.uid.as_str(), symbol_b.uid.as_str()),
                ],
                &[],
                &[],
            )
            .unwrap();

        assert_eq!(
            store.pending_regex_scope_count().unwrap(),
            1,
            "four payload entries, one repo, one queued scope"
        );
    }
}

#[cfg(test)]
mod strategy_replacement_tests {
    use super::*;

    #[test]
    fn strategy_replacement_rolls_back_opposite_cleanup_and_policy_in_both_directions() {
        for to_vault in [true, false] {
            let store = GraphStore::in_memory().unwrap();
            let repo = Repo {
                uid: repo_uid("test", "https://example.com/org/transition"),
                url: "https://example.com/org/transition".into(),
                indexed_sha: "old-sha".into(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: None,
            };
            let root = "/bare/transition";
            let vault = Vault {
                uid: vault_uid("test", root),
                name: repo.url.clone(),
                root_path: root.into(),
                instance_id: "test".into(),
            };
            store.insert_repo(&repo).unwrap();
            store
                .set_repo_index_policy(&repo.uid, "old-policy")
                .unwrap();
            if to_vault {
                let file = File {
                    uid: format!("file:{}:old", repo.uid),
                    path: "old.rs".into(),
                    repo_uid: repo.uid.clone(),
                    content_hash: "old-file".into(),
                };
                let mut symbol = super::copy_from_tests::plain_symbol(1);
                symbol.repo_uid = repo.uid.clone();
                symbol.file_path = file.path.clone();
                store
                    .bulk_index_write(
                        std::slice::from_ref(&file),
                        std::slice::from_ref(&symbol),
                        &[(&repo.uid, &file.uid)],
                        &[(&file.uid, &symbol.uid)],
                        &[],
                        &[],
                    )
                    .unwrap();
            } else {
                store.insert_vault(&vault).unwrap();
                let note = Note {
                    uid: format!("note:{}:old", vault.uid),
                    vault_uid: vault.uid.clone(),
                    file_path: "old.md".into(),
                    title: "Old note".into(),
                    note_kind: nestweaver_schema::NoteKind::General,
                    word_count: 2,
                    content_hash: "old-note".into(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: None,
                    embedding: None,
                };
                store.insert_note(&note).unwrap();
                store.insert_vault_note_edge(&vault.uid, &note.uid).unwrap();
            }
            let before_repo = format!("{:?}", store.repo_deletion_snapshot(&repo.uid).unwrap());
            let before_vault = format!("{:?}", store.vault_deletion_snapshot(&vault.uid).unwrap());
            let before_files = format!("{:?}", store.list_files_by_repo(&repo.uid).unwrap());
            let before_notes = format!("{:?}", store.list_notes(None).unwrap());
            let before_symbols = store.count_symbols().unwrap();
            let mut replacement = RepoStrategyReplacement {
                repo: repo.clone(),
                bare_root: root.into(),
                policy: if to_vault {
                    "vault:new-policy".into()
                } else {
                    "new-policy".into()
                },
                to_vault,
                remove_opposite: true,
            };
            replacement.repo.indexed_sha = "new-sha".into();
            FAIL_STRATEGY_AFTER_CLEANUP.with(|fail| fail.set(true));
            let result = if to_vault {
                store
                    .bulk_vault_reindex_write_with_strategy(
                        &vault,
                        false,
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        Some(&replacement),
                    )
                    .map(|_| ())
            } else {
                store
                    .bulk_reindex_write_with_strategy(
                        &repo.uid,
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        &[],
                        Some(&replacement),
                    )
                    .map(|_| ())
            };
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("after strategy cleanup")
            );
            assert_eq!(
                format!("{:?}", store.repo_deletion_snapshot(&repo.uid).unwrap()),
                before_repo
            );
            assert_eq!(
                format!("{:?}", store.vault_deletion_snapshot(&vault.uid).unwrap()),
                before_vault
            );
            assert_eq!(
                format!("{:?}", store.list_files_by_repo(&repo.uid).unwrap()),
                before_files
            );
            assert_eq!(
                format!("{:?}", store.list_notes(None).unwrap()),
                before_notes
            );
            assert_eq!(store.count_symbols().unwrap(), before_symbols);
            assert_eq!(
                store.lookup_repo(&repo.uid).unwrap().unwrap().indexed_sha,
                "old-sha"
            );
            assert_eq!(
                store.get_repo_index_policy(&repo.uid).unwrap().as_deref(),
                Some("old-policy")
            );
        }
    }

    #[test]
    fn strategy_descriptor_cannot_delete_an_unrelated_vault() {
        let store = GraphStore::in_memory().unwrap();
        let repo = Repo {
            uid: repo_uid("test", "https://example.com/org/code"),
            url: "https://example.com/org/code".into(),
            indexed_sha: "sha".into(),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: None,
        };
        store.insert_repo(&repo).unwrap();
        let vault = Vault {
            uid: vault_uid("test", "/bare/other"),
            name: "https://example.com/org/other".into(),
            root_path: "/bare/other".into(),
            instance_id: "test".into(),
        };
        store.insert_vault(&vault).unwrap();
        let replacement = RepoStrategyReplacement {
            repo: repo.clone(),
            bare_root: vault.root_path.clone(),
            policy: "policy".into(),
            to_vault: false,
            remove_opposite: true,
        };
        let error = store
            .bulk_reindex_write_with_strategy(
                &repo.uid,
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                Some(&replacement),
            )
            .unwrap_err();
        assert!(error.to_string().contains("another repository"));
        assert!(store.lookup_vault(&vault.uid).is_ok());
    }
    #[test]
    fn strategy_descriptor_cannot_replace_an_unrelated_destination_vault() {
        let store = GraphStore::in_memory().unwrap();
        let repo = Repo {
            uid: repo_uid("test", "https://example.com/org/destination"),
            url: "https://example.com/org/destination".into(),
            indexed_sha: "old-sha".into(),
            staleness_commits_behind: 0,
            instance_id: "test".into(),
            name: None,
            root_path: None,
        };
        store.insert_repo(&repo).unwrap();
        store
            .set_repo_index_policy(&repo.uid, "old-policy")
            .unwrap();
        let incumbent = Vault {
            uid: vault_uid("test", "/bare/shared-root"),
            name: "https://example.com/org/incumbent".into(),
            root_path: "/bare/shared-root".into(),
            instance_id: "test".into(),
        };
        store.insert_vault(&incumbent).unwrap();
        let note = Note {
            uid: "note:incumbent-owner".into(),
            vault_uid: incumbent.uid.clone(),
            file_path: "retained.md".into(),
            title: "Retain incumbent content".into(),
            note_kind: nestweaver_schema::NoteKind::General,
            word_count: 3,
            content_hash: "incumbent-content-hash".into(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_note(&note).unwrap();
        store
            .insert_vault_note_edge(&incumbent.uid, &note.uid)
            .unwrap();
        let target = Vault {
            name: repo.url.clone(),
            ..incumbent.clone()
        };
        for remove_opposite in [true, false] {
            let mut replacement = RepoStrategyReplacement {
                repo: repo.clone(),
                bare_root: incumbent.root_path.clone(),
                policy: "vault:new-policy".into(),
                to_vault: true,
                remove_opposite,
            };
            replacement.repo.indexed_sha = "new-sha".into();
            let error = store
                .bulk_vault_reindex_write_with_strategy(
                    &target,
                    true,
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    Some(&replacement),
                )
                .unwrap_err();
            assert!(error.to_string().contains("another repository"));
            assert_eq!(
                store.lookup_vault(&incumbent.uid).unwrap().name,
                incumbent.name
            );
            let retained = store.list_notes(Some(&incumbent.uid)).unwrap();
            assert_eq!(retained.len(), 1);
            assert_eq!(retained[0].uid, note.uid);
            assert_eq!(retained[0].title, note.title);
            assert_eq!(retained[0].content_hash, note.content_hash);
            assert_eq!(
                store.lookup_repo(&repo.uid).unwrap().unwrap().indexed_sha,
                "old-sha"
            );
            assert_eq!(
                store.get_repo_index_policy(&repo.uid).unwrap().as_deref(),
                Some("old-policy")
            );
        }
    }
}

#[cfg(test)]
mod references_code_plan_tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    thread_local! {
        static PLANS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    // Called only by the real insertion path, with its exact query and bound
    // rows. Disabled for ordinary tests and all timed iterations.
    pub(super) fn capture_actual_plan(
        conn: &crate::db::StoreConnection<'_>,
        query: &str,
        rows: &lbug::Value,
    ) -> Result<(), StoreError> {
        if !PLANS.with(|plans| plans.borrow().is_some()) {
            return Ok(());
        }
        let mut statement = conn.prepare(&format!("EXPLAIN {query}")).map_err(|error| {
            StoreError::Query(format!("prepare actual sidecar EXPLAIN: {error}"))
        })?;
        let result = conn
            .execute(&mut statement, vec![("rows", rows.clone())])
            .map_err(|error| StoreError::Query(format!("actual sidecar EXPLAIN: {error}")))?;
        let plan = result.to_string();
        PLANS.with(|plans| plans.borrow_mut().as_mut().unwrap().push(plan));
        Ok(())
    }

    fn seed() -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_repo(&Repo {
                uid: "repo:dialect".into(),
                url: "https://example.com/plan".into(),
                indexed_sha: "sha".into(),
                staleness_commits_behind: 0,
                instance_id: "test".into(),
                name: None,
                root_path: None,
            })
            .unwrap();
        store
            .insert_vault(&Vault {
                uid: "vlt:plan".into(),
                name: "plan".into(),
                root_path: "/plan".into(),
                instance_id: "test".into(),
            })
            .unwrap();
        store
            .insert_note(&Note {
                uid: "note:plan".into(),
                vault_uid: "vlt:plan".into(),
                file_path: "plan.md".into(),
                title: "Plan".into(),
                note_kind: nestweaver_schema::NoteKind::General,
                word_count: 1,
                content_hash: "hash".into(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        store
            .insert_section(&Section {
                uid: "section:plan".into(),
                note_uid: "note:plan".into(),
                heading_uid: None,
                start_line: 1,
                end_line: 1,
                text_hash: "hash".into(),
                text_content: "Plan".into(),
                word_count: 1,
                pagerank_score: None,
            })
            .unwrap();
        add_symbols(&store, 0..1000);
        store
    }

    fn add_symbols(store: &GraphStore, range: std::ops::Range<usize>) {
        let symbols: Vec<_> = range.map(super::copy_from_tests::plain_symbol).collect();
        store
            .bulk_index_write(&[], &symbols, &[], &[], &[], &[])
            .unwrap();
    }

    #[test]
    fn sidecar_reader_reuses_two_prepares_and_observes_only_its_transaction() {
        let store = seed();
        let mut other = store.lookup_note("note:plan").unwrap();
        other.uid = "note:other".into();
        other.file_path = "other.md".into();
        store.insert_note(&other).unwrap();
        let mut other_section = store.lookup_section("section:plan").unwrap();
        other_section.uid = "section:other".into();
        other_section.note_uid = other.uid.clone();
        store.insert_section(&other_section).unwrap();
        let mut excluded = other.clone();
        excluded.uid = "note:excluded".into();
        excluded.file_path = "excluded.md".into();
        store.insert_note(&excluded).unwrap();
        store
            .batch_insert_note_section_edges(&[
                ("note:plan", "section:plan"),
                ("note:other", "section:other"),
            ])
            .unwrap();
        let seed_conn = store.begin_transaction().unwrap();
        GraphStore::batch_insert_note_to_symbol_edges_on(
            &seed_conn,
            &[
                ("note:plan", "sym:plain:0000", 0.75, "note-source"),
                ("note:other", "sym:plain:0001", 0.25, "other-note-source"),
                ("note:excluded", "sym:plain:0004", 0.125, "excluded-source"),
            ],
        )
        .unwrap();
        GraphStore::batch_insert_section_to_symbol_edges_on(
            &seed_conn,
            &[
                ("section:plan", "sym:plain:0002", 0.5, "section-source"),
                (
                    "section:other",
                    "sym:plain:0003",
                    0.375,
                    "other-section-source",
                ),
            ],
        )
        .unwrap();
        store.commit_transaction(&seed_conn).unwrap();
        drop(seed_conn);
        let all_before = store.list_references_code_edges().unwrap();
        let conn = store.begin_transaction().unwrap();
        let boundary = SIDECAR_READ_PREPARES.with(std::cell::Cell::get);
        let mut reader = GraphStore::cross_domain_edge_reader_on(&conn).unwrap();
        let expected = vec![
            (
                "note:plan".to_string(),
                "sym:plain:0000".to_string(),
                0.75,
                "note-source".to_string(),
            ),
            (
                "section:plan".to_string(),
                "sym:plain:0002".to_string(),
                0.5,
                "section-source".to_string(),
            ),
        ];
        for _ in 0..16 {
            assert_eq!(reader.read("note:plan").unwrap(), expected);
            let other_edges = reader.read("note:other").unwrap();
            assert_eq!(other_edges.len(), 2);
            assert!(
                other_edges
                    .iter()
                    .all(|(from, _, _, _)| from.ends_with(":other"))
            );
            assert!(reader.read("note:missing").unwrap().is_empty());
        }
        assert_eq!(
            SIDECAR_READ_PREPARES.with(std::cell::Cell::get) - boundary,
            2,
            "actual prepare calls must stay constant across scalar UID reads"
        );
        assert_eq!(
            GraphStore::cross_domain_edges_for_note_on(&conn, "note:plan").unwrap(),
            expected
        );
        assert_eq!(
            SIDECAR_READ_PREPARES.with(std::cell::Cell::get) - boundary,
            4,
            "the one-note compatibility wrapper uses the same two prepared queries"
        );
        // Writes after reader construction must be visible through THIS
        // transaction, rather than an off-connection lookup or cached rows.
        GraphStore::delete_cross_domain_edge_on(
            &conn,
            true,
            "note:plan",
            "sym:plain:0000",
            0.75,
            "note-source",
        )
        .unwrap();
        GraphStore::batch_insert_note_to_symbol_edges_on(
            &conn,
            &[("note:plan", "sym:plain:0005", 0.625, "transaction-only")],
        )
        .unwrap();
        let changed = reader.read("note:plan").unwrap();
        assert_eq!(changed.len(), 2);
        assert!(changed.iter().any(|edge| edge.1 == "sym:plain:0005"
            && edge.2 == 0.625
            && edge.3 == "transaction-only"));
        assert!(!changed.iter().any(|edge| edge.1 == "sym:plain:0000"));
        assert_eq!(reader.read("note:other").unwrap().len(), 2);
        drop(reader);
        // A genuine failure after those mutations must preserve the whole
        // old graph on rollback, including the unrelated excluded source.
        assert!(conn.query("CREATE (:Note {uid: 'note:plan'})").is_err());
        // The failed native CREATE automatically aborts this transaction;
        // there is no active transaction left for an explicit ROLLBACK.
        drop(conn);
        assert_eq!(store.list_references_code_edges().unwrap(), all_before);
        let verify = store.begin_transaction().unwrap();
        assert_eq!(
            GraphStore::cross_domain_edges_for_note_on(&verify, "note:plan").unwrap(),
            expected
        );
        store.rollback_transaction(&verify).unwrap();
    }

    fn insert_fixed_batch_and_rollback(store: &GraphStore) -> Duration {
        let destinations: Vec<_> = (0..100)
            .map(|number| format!("sym:plain:{number:04}"))
            .collect();
        let notes: Vec<_> = destinations
            .iter()
            .map(|uid| ("note:plan", uid.as_str(), 1.0, "mention"))
            .collect();
        let sections: Vec<_> = destinations
            .iter()
            .map(|uid| ("section:plan", uid.as_str(), 1.0, "mention"))
            .collect();
        let transaction = store.begin_transaction().unwrap();
        let started = Instant::now();
        assert_eq!(
            GraphStore::batch_insert_note_to_symbol_edges_on(&transaction, &notes).unwrap(),
            1
        );
        assert_eq!(
            GraphStore::batch_insert_section_to_symbol_edges_on(&transaction, &sections).unwrap(),
            1
        );
        let elapsed = started.elapsed();
        transaction.query("ROLLBACK").unwrap();
        elapsed
    }

    fn assert_actual_plans(store: &GraphStore, symbol_count: usize) {
        PLANS.with(|plans| *plans.borrow_mut() = Some(Vec::new()));
        insert_fixed_batch_and_rollback(store);
        let plans = PLANS.with(|plans| plans.borrow_mut().take().unwrap());
        assert_eq!(plans.len(), 2, "capture both real insert paths");
        for (kind, plan) in ["note", "section"].into_iter().zip(plans) {
            eprintln!("REFERENCES_CODE {kind}, symbols={symbol_count}:\n{plan}");
            let compact: String = plan
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .flat_map(char::to_lowercase)
                .collect();
            assert!(
                !compact.is_empty(),
                "EXPLAIN must return its actual physical plan"
            );
            assert!(
                !compact.contains("crossproduct"),
                "{kind} still cross-products: {plan}"
            );
            assert!(
                compact.contains("indexscan")
                    || compact.contains("primarykey")
                    || compact.contains("hashjoin"),
                "{kind} must demonstrate PK lookup or hash join: {plan}"
            );
        }
        assert_eq!(
            store.count_references_code_edges().unwrap(),
            0,
            "all experimental writes roll back"
        );
    }

    #[test]
    fn references_code_actual_insert_plans_use_pk_or_hash_join_without_cross_product() {
        assert_actual_plans(&seed(), 1000);
    }

    #[test]
    #[ignore = "explicit 1k/50k scaling witness; run once on an otherwise quiet worker"]
    fn references_code_insert_cost_does_not_scale_with_symbol_count() {
        let store = seed();
        let mut medians = Vec::new();
        for count in [1000, 50_000] {
            if count == 50_000 {
                add_symbols(&store, 1000..count);
            }
            assert_actual_plans(&store, count);
            insert_fixed_batch_and_rollback(&store); // warm the actual statement/index path
            let mut measurements: Vec<_> = (0..5)
                .map(|_| insert_fixed_batch_and_rollback(&store))
                .collect();
            measurements.sort();
            let median = measurements[measurements.len() / 2];
            eprintln!(
                "REFERENCES_CODE fixed 100 note + 100 section edges, symbols={count}, median_us={}, samples_us={:?}",
                median.as_micros(),
                measurements
                    .iter()
                    .map(Duration::as_micros)
                    .collect::<Vec<_>>()
            );
            medians.push(median);
        }
        let ratio = medians[1].as_secs_f64() / medians[0].as_secs_f64();
        eprintln!("REFERENCES_CODE 50k/1k median insert ratio={ratio:.4}");
        assert!(
            ratio <= 2.0,
            "canonical 2x scaling bound failed: {ratio:.4}"
        );
    }
}

#[cfg(test)]
mod php_static_call_cleanup_tests {
    use super::*;
    use nestweaver_schema::{EdgeEvidence, EdgeType, ResolvedEdge, Symbol, SymbolKind, Visibility};

    #[test]
    fn php_peer_cleanup_preserves_instance_constructor_and_escaped_marker_evidence() {
        let store = GraphStore::in_memory().unwrap();
        for (uid, kind, file, repo) in [
            ("caller", SymbolKind::Function, "main.php", "repo:php"),
            ("other", SymbolKind::Function, "other.php", "repo:other"),
            ("free", SymbolKind::Function, "lib.php", "repo:php"),
            ("static", SymbolKind::Method, "lib.php", "repo:php"),
            ("instance", SymbolKind::Method, "lib.php", "repo:php"),
            ("constructor", SymbolKind::Class, "lib.php", "repo:php"),
            ("escaped", SymbolKind::Method, "lib.php", "repo:php"),
        ] {
            store
                .insert_symbol(&Symbol {
                    uid: uid.into(),
                    name: uid.into(),
                    kind,
                    repo_uid: repo.into(),
                    file_path: file.into(),
                    start_line: 1,
                    end_line: 1,
                    signature: String::new(),
                    summary: None,
                    content_hash: uid.into(),
                    embedding: None,
                    pagerank_score: None,
                    is_entry_point: false,
                    entry_point_kind: None,
                    visibility: Visibility::Public,
                    type_info: None,
                    framework_hint: None,
                    canonical_id: None,
                })
                .unwrap();
        }
        for (source, target, kind, note) in [
            ("caller", "free", "php_namespace_function", None),
            ("caller", "static", "php_static_method", None),
            ("caller", "instance", "type_lookup", None),
            ("caller", "constructor", "type_lookup", None),
            (
                "caller",
                "escaped",
                "type_lookup",
                Some(r#""kind":"php_static_method""#),
            ),
            ("other", "static", "php_static_method", None),
        ] {
            store
                .insert_edge(&ResolvedEdge {
                    source_uid: source.into(),
                    target_uid: target.into(),
                    edge_type: EdgeType::Calls,
                    confidence: 1.0,
                    link_type: None,
                    evidence: vec![EdgeEvidence {
                        kind: kind.into(),
                        weight: 1.0,
                        note: note.map(str::to_owned),
                    }],
                })
                .unwrap();
        }
        {
            let conn = store.conn().unwrap();
            GraphStore::delete_function_calls_for_files_on(&conn, "repo:php", &["main.php"])
                .unwrap();
        }
        let mut remaining: Vec<_> = store
            .load_typed_edges()
            .unwrap()
            .into_iter()
            .map(|edge| (edge.0, edge.1))
            .collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                ("caller".into(), "constructor".into()),
                ("caller".into(), "escaped".into()),
                ("caller".into(), "instance".into()),
                ("other".into(), "static".into()),
            ]
        );
    }
}
