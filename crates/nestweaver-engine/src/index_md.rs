//! Markdown indexing pipeline — the walking-skeleton sibling of `index.rs`.
//!
//! Walks a vault directory, parses each `.md` file with the markdown parser,
//! and persists flat `Note` nodes alongside a single `Vault` node. No
//! headings, sections, wikilinks, or PPR integration yet — those land in
//! later phases.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::content_reader::ContentReader;
use anyhow::Context;
use globset::GlobSet;
use indicatif::{ProgressBar, ProgressStyle};
use nestweaver_parser::{ParsedNote, RawTag, RawWikilink, TagSource, is_markdown, parse_markdown};
/// Re-exported for callers of [`skip_excluded_by_request`] and the refresh
/// results' `skipped` rows.
pub use nestweaver_parser::{SkipReasonCode, SkippedFile};
use nestweaver_schema::{
    EdgeType, Heading, Note, Repo, ResolvedEdge, Section, Tag, Vault, heading_uid, note_uid,
    repo_uid, section_uid, tag_uid, vault_uid,
};
use nestweaver_store::GraphStore;
mod derivation;
pub use derivation::{
    MARKDOWN_LINK_DERIVATION_VERSION, refresh_indexed_markdown_derivation,
    refresh_registered_markdown_policy,
};
// walkdir replaced by ContentReader::list_files() — only sidecar/taxonomy paths
// still use direct fs access.

/// Outcome of a markdown index run.
///
/// nw-345: every link count below names the POPULATION it counts. One run
/// legitimately produces several and they do not agree, and calling them all
/// "wikilinks" made a single run report two different numbers for the same
/// English phrase with neither definition disclosed anywhere. In descending
/// size, for one vault:
///
/// - OCCURRENCES — one per wikilink instance in the parse.
/// - SECTION TARGETS — distinct (source section, target text). This is what the
///   graph stores: an `UnresolvedWikilink` uid is derived from the source
///   section plus the target, so two identical links in one section are one
///   node.
/// - TARGETS — distinct (source note, target text). This is what `broken-links`
///   and `doc-stats` report, because `GraphStore::broken_wikilinks` dedupes on
///   (source_uid, wikilink_text) and `source_uid` there is the NOTE.
/// - EDGES — one per resolved CANDIDATE, so a single ambiguous link contributes
///   N of them.
///
/// The de-duplication in `broken_wikilinks` was introduced for a PRESENTATION
/// reason — collapsing N near-identical rows for one ambiguous link — and
/// silently became a counting semantic when `doc_stats` called `len()` on the
/// result. A de-duplication that exists to make a list readable is not a
/// definition of a metric. Do NOT "fix" these numbers by making them agree;
/// they are measuring different things and all of them are wanted.
pub struct MarkdownIndexResult {
    pub vault_uid: String,
    pub vault_name: String,
    pub notes_count: usize,
    pub headings_count: usize,
    pub sections_count: usize,
    pub tags_count: usize,
    /// One per resolved CANDIDATE — an ambiguous link contributes N.
    pub resolved_link_edges: usize,
    /// One per unresolved link INSTANCE in the parse.
    pub unresolved_link_occurrences: usize,
    /// Distinct (source section, target) — the granularity the graph stores.
    pub unresolved_link_section_targets: usize,
    /// Distinct (source note, target) — what `broken-links` / `doc-stats` show.
    pub unresolved_link_targets: usize,
    pub skipped: Vec<SkippedFile>,
    /// nw-585: notes this run indexed WITHOUT their frontmatter because the
    /// YAML would not parse (vault-relative). Not in `skipped`: they were
    /// indexed, and a skip row would mark the vault's coverage degraded.
    pub frontmatter_unparsed: Vec<SkippedFile>,
}

/// Full-refresh outcome with the committed cascade count. Kept separate from
/// [`MarkdownIndexResult`] so existing callers that construct or destructure
/// the stable index result are not broken by an added public field.
pub struct MarkdownRefreshResult {
    pub index: MarkdownIndexResult,
    pub notes_deleted: usize,
    pub publication: crate::manifest::GraphMutationPublicationOutcome,
    pub notes_near_size_limit: Vec<NearLimitNote>,
    /// Vault-relative paths actually read with invalid UTF-8 in this run.
    pub invalid_utf8_notes: Vec<String>,
    /// False when a reader could not determine quality for a note it read.
    pub utf8_quality_complete: bool,
}

/// The reason a `.brainignore` exclusion carries on a skip row.
pub const BRAINIGNORE_SKIP_REASON: &str = "matched .brainignore pattern";

/// nw-196: THE predicate for "this note was skipped because the operator asked
/// for it" (a `.brainignore` pattern). One rule drives the refresh summary's
/// "Excluded by request" count, `brain refresh --json`'s per-row
/// `excluded_by_request`, and `--fail-on-skip`, which never fails on such a
/// row. Config-requested (`--ignore`) exclusions never become skip rows at
/// all, so they need no arm here.
pub fn skip_excluded_by_request(reason_code: SkipReasonCode, reason: &str) -> bool {
    matches!(reason_code, SkipReasonCode::Ignored) && reason == BRAINIGNORE_SKIP_REASON
}

/// nw-959: whether one skip row is a coverage loss. Only skips the vault's own
/// policy chose are exempt; every other row stays a loss, so a new skip kind is
/// DEGRADED until someone decides it is policy here.
///
/// Exempt (nothing the operator wanted indexed was lost; the rows are still
/// listed and counted, as "Excluded by request" or "Not indexed by policy"):
/// - `Ignored`: a `.brainignore` match, a directory pruned by the default
///   skip-dir policy, or a configured exclude.
/// - `Unsupported` rows that start with [`crate::index::SYMLINK_ROW_PREFIX`]
///   (a symlink the walk does not follow).
///
/// Every other code and every other `Ignored` or `Unsupported` reason degrades
/// coverage. That includes the "ignore file could not be applied" row
/// ([`crate::index::IGNORE_FILE_ROW_PREFIX`]): its rule was dropped, so paths
/// it meant to exclude may have been indexed (over-inclusion), which the
/// operator must hear about. Also a git-tracked file dropped by `.gitignore`,
/// and:
/// `Oversized`, `Binary`, `ReadError` (including an unreadable directory),
/// `ParseError`, `Cancelled`, `Other` (including pending watcher
/// reconciliation). `markdown_derivation::is_coverage_gap` answers a different
/// question (can a link be derived without this note) and deliberately does not
/// treat `Oversized` and `Binary` as gaps; that is unchanged.
pub fn skip_degrades_coverage(reason_code: SkipReasonCode, reason: &str) -> bool {
    match reason_code {
        SkipReasonCode::Ignored => {
            !(reason == BRAINIGNORE_SKIP_REASON
                || reason.starts_with(crate::index::VAULT_PRUNED_DIR_ROW_PREFIX)
                || reason.starts_with(crate::index::CONFIGURED_DIR_EXCLUDE_ROW_PREFIX)
                || reason.starts_with(crate::index::CONFIGURED_FILE_EXCLUDE_PATTERN_ROW_PREFIX)
                || reason.starts_with(crate::index::CONFIGURED_FILE_EXCLUDE_ROW_PREFIX))
        }
        SkipReasonCode::Unsupported => !reason.starts_with(crate::index::SYMLINK_ROW_PREFIX),
        _ => true,
    }
}

/// Whether a vault run's coverage is degraded: some note was skipped for a
/// reason that is a real loss (see [`skip_degrades_coverage`]). Skips the
/// operator asked for or that policy chose (`.brainignore`, symlinks,
/// default-pruned directories) are complete coverage on every route.
pub fn vault_coverage_degraded(skipped: &[SkippedFile]) -> bool {
    skipped
        .iter()
        .any(|row| skip_degrades_coverage(row.reason_code, &row.reason))
}

/// [`skip_degrades_coverage`] for a skip row as it crosses the daemon wire. An
/// unknown code (a newer or older peer) degrades: coverage is never reported
/// cleaner than the evidence supports.
pub fn skip_wire_degrades_coverage(reason_code: &str, reason: &str) -> bool {
    serde_json::from_value::<SkipReasonCode>(serde_json::Value::String(reason_code.to_string()))
        .map_or(true, |code| skip_degrades_coverage(code, reason))
}

/// [`skip_excluded_by_request`] for a skip row as it crosses the daemon wire
/// (`IndexSkipDetail`: the snake_case `reason_code` string and its `detail`).
/// The same rule, not a second one: the wire code is parsed back into the
/// enum, and an unknown code is never "requested".
pub fn skip_wire_excluded_by_request(reason_code: &str, reason: &str) -> bool {
    serde_json::from_value::<SkipReasonCode>(serde_json::Value::String(reason_code.to_string()))
        .is_ok_and(|code| skip_excluded_by_request(code, reason))
}

/// Canonical full-refresh summary shared by direct CLI and daemon progress.
///
/// nw-196: this is the ONLY call site `format_markdown_refresh_summary` has in
/// `src/main.rs` (the `brain refresh` full-refresh branch), which is what
/// makes this the right — and sufficient — place to fix. `brain add` already
/// printed each skipped file's path and reason itself (`"  {path} - {reason}"`,
/// in `src/main.rs`'s vault-add arm); `brain refresh` called this function and
/// got only the aggregate "Coverage DEGRADED: N note file(s) skipped." line,
/// with no way to learn which N. Per the standing lesson here (nw-217: two
/// implementations of one disclosure drift), the fix is not a second itemised
/// printer for `refresh` — it is making the summary EVERY caller of this
/// function already prints include the same detail `brain add` prints
/// separately, so the one shared function becomes the one reporting path.
/// Matches `brain add`'s per-line format exactly (`  {path} - {reason}`) so
/// the two commands read as one contract, not two coincidentally similar ones.
pub fn format_markdown_refresh_summary(result: &MarkdownRefreshResult) -> String {
    let mut summary = format!(
        "Refreshed vault '{}': dropped {} stale note(s), reindexed {} note(s), \
         {} heading(s), {} section(s), {} tag(s), {} wikilink edge(s), \
         {} unresolved link occurrence(s) across {} distinct target(s).",
        result.index.vault_name,
        result.notes_deleted,
        result.index.notes_count,
        result.index.headings_count,
        result.index.sections_count,
        result.index.tags_count,
        result.index.resolved_link_edges,
        result.index.unresolved_link_occurrences,
        result.index.unresolved_link_targets,
    );
    if !result.index.skipped.is_empty() {
        let skipped = &result.index.skipped;
        let excluded = skipped
            .iter()
            .filter(|file| skip_excluded_by_request(file.reason_code, &file.reason))
            .count();
        let degraded_rows: Vec<&SkippedFile> = skipped
            .iter()
            .filter(|file| skip_degrades_coverage(file.reason_code, &file.reason))
            .collect();
        let degraded = degraded_rows.len();
        let by_policy = skipped.len() - degraded - excluded;
        if degraded > 0 {
            // An unreadable directory is a directory row, not a note file.
            let unit = if degraded_rows
                .iter()
                .any(|file| file.reason.starts_with("directory `"))
            {
                "path(s)"
            } else {
                "note file(s)"
            };
            summary.push_str(&format!(" Coverage DEGRADED: {degraded} {unit} skipped."));
        }
        if excluded > 0 {
            summary.push_str(&format!(" Excluded by request: {excluded} note file(s)."));
        }
        if by_policy > 0 {
            summary.push_str(&format!(" Not indexed by policy: {by_policy} path(s)."));
        }
        for sf in &result.index.skipped {
            summary.push_str(&format!("\n  {} - {}", sf.path, sf.reason));
        }
    }
    if let Some(unparsed) = frontmatter_unparsed_summary(&result.index.frontmatter_unparsed) {
        summary.push('\n');
        summary.push_str(&unparsed);
    }
    if !result.notes_near_size_limit.is_empty() {
        summary.push_str(&format!(
            "\nNotes approaching the size limit ({}):",
            result.notes_near_size_limit.len()
        ));
        for note in &result.notes_near_size_limit {
            summary.push_str(&format!("\n  {} - {} bytes", note.path, note.bytes));
        }
    }
    summary
}

/// nw-585: the per-run disclosure of notes indexed without their frontmatter,
/// in the `  {path} - {reason}` shape the skip list beside it uses, or `None`
/// when there are none. ONE spelling for every vault route's output (the
/// full-refresh summary, the `--since` messages, direct `brain add`), and the
/// same label `brain status` prints, so one grep finds both.
pub fn frontmatter_unparsed_summary(rows: &[SkippedFile]) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let mut summary = format!(
        "Notes indexed without frontmatter (unparsable YAML): {}",
        rows.len()
    );
    for row in rows {
        summary.push_str(&format!("\n  {} - {}", row.path, row.reason));
    }
    Some(summary)
}

/// Directory names skipped when walking a vault.
///
/// nw-436 review (FIX 1): this used to be a 9-entry list, and switching vault
/// walks from `crate::index::SKIP_DIRS` (the code list, 32 entries) to THIS
/// list — the nw-436 fix — admitted `.claude` (intended) and 24 OTHER
/// directory names that were never evaluated (`.venv`, `venv`, `vendor`,
/// `Pods`, `coverage`, `__pycache__`, `.tox`, `.mypy_cache`, `.ruff_cache`,
/// `playwright-report`, `test-results`, `.expo`, `.wrangler`, `.astro`,
/// `public`, `out`, `.output`, `storybook-static`, `.gradle`, `env`, `.pio`,
/// `.superpowers`, ...). Measured: a vault with one `.md` planted under each
/// of 16 such directories reported `Indexed 17 notes` — all of them. A vault
/// living near a Python/Node project, or a home directory doubling as a vault
/// root, would silently ingest thousands of vendored `README.md`s into a
/// personal knowledge graph — a WORSE version of the defect nw-436 exists to
/// fix: instead of silently dropping content, silently ingesting noise.
///
/// So this list is now `crate::index::SKIP_DIRS` VERBATIM, minus the two
/// directories that hold user-authored content in a vault (`.claude`,
/// `.superpowers` — both are agent skills/instructions the operator wrote,
/// the nw-436 population), plus the two vault-only entries code repos never
/// have (`.obsidian`, `.trash`). The principle: a vault should still skip
/// build output, vendored dependencies and tool artefacts (that noise is not
/// notes, in a vault or a repo) while admitting user-authored agent content.
/// `.claude`/`.superpowers` and `.obsidian`/`.trash` are decided explicitly,
/// not defaulted: the former look user-authored (skills/instructions the
/// operator wrote); the latter are Obsidian's own app config and recycle
/// bin — never notes, by construction — which is also why both are in
/// `index::UNDISCLOSED_PRUNES` rather than degrading every vault's coverage
/// forever (see that constant's doc comment).
///
/// DO NOT hand-curate this list again without checking it against
/// `crate::index::SKIP_DIRS` — the whole point of nw-436's review is that a
/// list built independently drifts silently, in either direction.
const SKIP_DIRS: &[&str] = &[
    ".obsidian",
    ".trash",
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    "vendor",
    "dist",
    "build",
    "coverage",
    ".next",
    ".nuxt",
    ".astro",
    ".wrangler",
    "test-results",
    "playwright-report",
    ".expo",
    ".venv",
    "venv",
    ".tox",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    "env",
    ".env",
    ".pio",
    "Pods",
    ".gradle",
    "public",
    "out",
    ".output",
    "storybook-static",
];

/// Returns true if `rel_path` lies under one of the vault `SKIP_DIRS`. Used to
/// post-filter results from `ContentReader::list_files()` which may not know
/// about vault-specific skip directories (e.g. `.obsidian`, `.trash`).
///
/// nw-652: through the shared predicate, with `has_file` answering its
/// manifest gate. A bare name match here would silently drop a `target/` note
/// folder that the walk — which applies the gate — deliberately admitted.
fn path_has_vault_skip_dir(rel_path: &Path, has_file: &dyn Fn(&Path) -> bool) -> bool {
    crate::index::path_in_skip_dirs(
        rel_path,
        SKIP_DIRS,
        crate::index::nothing_unskipped(),
        has_file,
    )
}

/// How a vault-relative path relates to the notes this vault indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VaultNoteEligibility {
    /// Not Markdown, or under a vault skip dir: never a note.
    NotANote,
    /// A Markdown note the user excluded with `.brainignore`. The full index
    /// discloses these; incremental paths just leave them out.
    Ignored,
    Eligible,
}

/// nw-653: the ONE eligibility rule. The full index, the incremental refresh
/// and the watcher's startup reconciliation all answer "which on-disk files
/// belong in the graph"; they call this so they cannot drift apart
/// (CONTRIBUTING, sibling gaps).
fn vault_note_eligibility(
    rel_path: &Path,
    reader: &dyn ContentReader,
    ignore_set: &GlobSet,
) -> VaultNoteEligibility {
    if !is_markdown(rel_path) || path_has_vault_skip_dir(rel_path, &|probe| reader.has_file(probe))
    {
        return VaultNoteEligibility::NotANote;
    }
    let rel_str = rel_path.to_string_lossy();
    if crate::brainignore::is_ignored(&rel_str, ignore_set) {
        tracing::debug!("brainignore: skipping {}", rel_str);
        return VaultNoteEligibility::Ignored;
    }
    VaultNoteEligibility::Eligible
}

fn is_eligible_vault_note(
    rel_path: &Path,
    reader: &dyn ContentReader,
    ignore_set: &GlobSet,
) -> bool {
    vault_note_eligibility(rel_path, reader, ignore_set) == VaultNoteEligibility::Eligible
}

/// Classify a failed note read the same way on every vault path: oversize and
/// binary are policy skips (nw-469, nw-355), anything else a read error.
fn note_read_failure_skip(rel_path: String, err: &anyhow::Error, limit_bytes: u64) -> SkippedFile {
    if let Some(oversized) = err.downcast_ref::<crate::content_reader::SourceTooLarge>() {
        return oversized_skip(rel_path, oversized.observed_bytes, limit_bytes);
    }
    if err
        .downcast_ref::<crate::content_reader::BinarySource>()
        .is_some()
    {
        return SkippedFile::binary(rel_path);
    }
    SkippedFile::new(
        rel_path,
        SkipReasonCode::ReadError,
        format!("read error: {err}"),
    )
}

/// nw-653: skips that mean "an index attempt tried and could not ingest this
/// note", as opposed to a policy decision made before reading it. Their
/// on-disk mtime is remembered so the watcher does not replay them on every
/// start (see [`SkippedNotesSidecar::unindexable_mtimes`]).
fn is_ingest_failure(code: SkipReasonCode) -> bool {
    matches!(
        code,
        SkipReasonCode::Binary | SkipReasonCode::ReadError | SkipReasonCode::ParseError
    )
}

/// A file's mtime in the fixed-width UTC representation notes record.
/// Fractional evidence distinguishes stopped-window edits within one second;
/// older seconds-format records differ once and migrate on the next replay.
fn file_mtime_string(path: &Path) -> Option<String> {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(format_modified_system_time)
}

/// nw-653: the vault paths whose graph state no longer matches disk, for the
/// brain watcher to replay as its first batch.
///
/// A watcher only learns about changes through filesystem events, and events
/// that arrive while nothing is processing them are gone: the daemon was
/// down, the watcher was wedged behind a deadlocked write gate, or launchd was
/// crash-looping the controller on a version mismatch. In the live repro a
/// watcher stuck for ~20 hours lost the create events of five notes, and every
/// later watcher reacted only to new events, so those notes never reached the
/// graph. Startup therefore diffs disk against the graph:
///
/// - an eligible note absent from the graph (a lost create);
/// - an indexed note whose file mtime differs from the one recorded when it
///   was ingested (a lost edit) — notes with no recorded mtime are left alone
///   rather than re-parsed on every start;
/// - an indexed note whose file no longer exists (a lost delete). Only
///   inferred when the scan found notes at all: an empty scan of an indexed
///   vault is an unreadable or unmounted directory, not a deletion (nw-287).
///
/// Cheap for large vaults: one directory walk, one `stat` per note and set
/// lookups. Nothing is read or parsed here, and an unchanged note is never in
/// the result. Returned paths are absolute, like watcher events.
pub(crate) fn vault_startup_drift(
    store: &GraphStore,
    vault_root: &Path,
    instance_id: &str,
    ignore_set: &GlobSet,
    note_limits: crate::index_limits::NoteLimits,
) -> Result<VaultStartupDrift, anyhow::Error> {
    let v_uid = vault_uid(instance_id, &vault_root.to_string_lossy());
    let indexed: HashMap<String, Option<String>> = store
        .list_notes(Some(&v_uid))
        .context("list indexed vault notes")?
        .into_iter()
        .map(|note| (note.file_path, note.modified_at))
        .collect();
    let reader = filesystem_note_reader(vault_root, note_limits);
    let unindexable = store
        .db_path()
        .map(load_skipped_notes_sidecar)
        .unwrap_or_default()
        .unindexable_mtimes;
    let mut seen = HashSet::new();
    let mut drift = Vec::new();
    let files = reader.list_files()?;
    // Same rule as the full and since routes: read the prune recorder right
    // after `list_files`. A note under such a directory is retained below
    // (only a NotFound stat infers a deletion); the caller discloses the
    // directory (nw-666), so a platform whose watcher subscribes at the root
    // still says why the notes beneath it are frozen.
    let unreadable = reader
        .skipped_dirs()
        .into_iter()
        .filter(|row| crate::content_reader::is_unreadable_reason(&row.reason))
        .collect();
    for rel_path in files {
        if !is_eligible_vault_note(&rel_path, &reader, ignore_set) {
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        let abs_path = vault_root.join(&rel_path);
        let meta = std::fs::metadata(&abs_path).ok();
        let on_disk = file_mtime_string(&abs_path);
        let drifted = match indexed.get(&rel_str) {
            // An oversized note the graph never held would only be skipped
            // (and is already disclosed) again; replaying it on every start
            // would buy a full publication for nothing. The same holds for a
            // note an earlier attempt could not read or parse, until the
            // file changes.
            None => {
                meta.as_ref()
                    .is_some_and(|meta| meta.len() <= reader.max_source_file_bytes())
                    && (on_disk.is_none()
                        || unindexable.get(&abs_path.to_string_lossy().into_owned())
                            != on_disk.as_ref())
            }
            Some(Some(recorded)) => on_disk.is_some_and(|on_disk| &on_disk != recorded),
            Some(None) => false,
        };
        if drifted {
            drift.push(abs_path);
        }
        seen.insert(rel_str);
    }
    if !seen.is_empty() {
        for rel_str in indexed.keys().filter(|path| !seen.contains(*path)) {
            let abs_path = vault_root.join(rel_str);
            if matches!(
                std::fs::symlink_metadata(&abs_path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ) {
                drift.push(abs_path);
            }
        }
    }
    drift.sort();
    Ok(VaultStartupDrift {
        paths: drift,
        unreadable,
    })
}

/// What [`vault_startup_drift`] found: the drifted note paths (absolute) and
/// the vault-relative directories the walk could not read (`.` when unknown).
#[derive(Debug, Default)]
pub(crate) struct VaultStartupDrift {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) unreadable: Vec<crate::content_reader::SkippedDir>,
}

/// Cap on per-file size to avoid pathological inputs (e.g. multi-MB log dumps
/// pasted into a note). Files above this size are skipped with a warning.
/// Per-file cap on note size. Files larger than this are skipped with a
/// logged warning. Architecture doc §9.7 specifies 1 MB as the default;
/// `[indexing].max_note_bytes` can raise or lower it. Multi-MB markdown
/// is almost always machine-generated (pasted logs, exported data dumps)
/// and parsing them takes seconds while tanking ranking quality.
#[allow(dead_code)] // default policy; tests and watcher fixtures still pin to it
pub(crate) const MAX_NOTE_SIZE_BYTES: u64 = crate::index_limits::DEFAULT_MAX_NOTE_BYTES;

/// Versioned sidecar written next to the graph: `<db>.skipped_notes.json`.
pub const SKIPPED_NOTES_SIDECAR_SUFFIX: &str = ".skipped_notes.json";
const SKIPPED_NOTES_SIDECAR_VERSION: u32 = 1;
const NOTES_NEAR_SIZE_LIMIT_RATIO: f64 = 0.5;
const SKIPPED_NOTES_LIST_CAP: usize = 50;

/// A note whose size exceeds 50% of the configured limit but is still indexed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NearLimitNote {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SkippedNotesSidecar {
    pub version: u32,
    /// Per vault root (absolute path), that vault's skipped rows. Paths inside
    /// a row stay vault-relative, except mirrored reconciliation debt, which
    /// is already absolute. One vault's full refresh replaces only its key;
    /// [`skipped_notes_status_json`] merges every vault. A v1 sidecar stored
    /// one flat list for the whole database. Those rows name no vault, so
    /// load keeps them under [`LEGACY_UNATTRIBUTED_VAULT_KEY`] until a full
    /// vault index rewrites the file.
    #[serde(default, deserialize_with = "deserialize_vault_keyed_rows")]
    pub skipped: BTreeMap<String, Vec<SkippedFile>>,
    /// Per vault root, notes still indexed but larger than half the configured
    /// limit. Same keying and status merge as [`Self::skipped`].
    #[serde(default, deserialize_with = "deserialize_vault_keyed_rows")]
    pub notes_near_size_limit: BTreeMap<String, Vec<NearLimitNote>>,
    /// Per vault root, whether that vault's skipped rows ran past
    /// [`SKIPPED_NOTES_LIST_CAP`] on the write that replaced them. An
    /// incremental merge only reloads the capped survivors, so it keeps the
    /// stored bit. [`skipped_notes_status_json`] ORs every vault. A
    /// database-wide `true` is kept on [`LEGACY_UNATTRIBUTED_VAULT_KEY`] so
    /// status still reports truncation. `false` names no truncated vault.
    #[serde(default, deserialize_with = "deserialize_truncation_bits")]
    pub skipped_truncated: BTreeMap<String, bool>,
    /// Per vault root, the near-size twin of [`Self::skipped_truncated`].
    #[serde(default, deserialize_with = "deserialize_truncation_bits")]
    pub near_limit_truncated: BTreeMap<String, bool>,
    /// nw-653: ABSOLUTE path -> whole-second mtime of each eligible note an
    /// index attempt could not ingest (binary, unreadable, unparseable). The
    /// watcher's startup reconciliation skips a missing note whose mtime still
    /// matches, instead of replaying a batch for it on every start; a changed
    /// file is retried. Absolute because this sidecar is shared by every vault
    /// in the database. Not capped like the lists above: it is bounded by the
    /// number of broken notes, and truncating it would bring the replays back.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unindexable_mtimes: std::collections::BTreeMap<String, String>,
    /// nw-653: per vault root, every note a failed brain-watcher startup
    /// reconciliation still owes the graph, as an ABSOLUTE path (the vault
    /// root itself when the drift could not be computed), with the failure as
    /// its reason. Keyed by vault because this sidecar is shared by every
    /// vault in the database: one vault's success must not clear another's
    /// debt. UNCAPPED and the source of truth: the capped `skipped` list
    /// mirrors these entries first so they are never the ones truncated, and
    /// status reports the full count. Only the watcher adds or clears entries.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub reconciliation_pending: std::collections::BTreeMap<String, Vec<SkippedFile>>,
    /// nw-585: ABSOLUTE path -> reason of every note indexed WITHOUT its
    /// frontmatter because the YAML would not parse. The note is in the graph
    /// (body, headings, H1 title), so this is deliberately not a `skipped`
    /// row: those count toward vault coverage, and a coverage gap marks the
    /// vault not current (nw-651). Absolute because the sidecar is shared by
    /// every vault. Every vault route re-derives its own entries: a full
    /// index replaces the vault's, a `--since` / watcher refresh replaces the
    /// notes it re-parsed and drops entries whose file is gone.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub frontmatter_unparsed: std::collections::BTreeMap<String, String>,
}

impl Default for SkippedNotesSidecar {
    fn default() -> Self {
        Self {
            version: SKIPPED_NOTES_SIDECAR_VERSION,
            skipped: BTreeMap::new(),
            notes_near_size_limit: BTreeMap::new(),
            skipped_truncated: BTreeMap::new(),
            near_limit_truncated: BTreeMap::new(),
            unindexable_mtimes: std::collections::BTreeMap::new(),
            reconciliation_pending: std::collections::BTreeMap::new(),
            frontmatter_unparsed: std::collections::BTreeMap::new(),
        }
    }
}

impl SkippedNotesSidecar {
    /// Every vault's skipped rows, vault-root order. Owed reconciliation rows
    /// stay ahead of that vault's other rows.
    #[cfg(test)]
    pub(crate) fn merged_skipped(&self) -> Vec<SkippedFile> {
        self.skipped.values().flatten().cloned().collect()
    }

    /// Every vault's near-size rows, vault-root order.
    pub(crate) fn merged_near(&self) -> Vec<NearLimitNote> {
        self.notes_near_size_limit
            .values()
            .flatten()
            .cloned()
            .collect()
    }
}

/// Rows from a v1 sidecar that named no vault. Not a filesystem path, so it
/// cannot collide with a vault root. A full index of any vault drops it.
const LEGACY_UNATTRIBUTED_VAULT_KEY: &str = "\u{0}legacy-unattributed";

/// Accept a per-vault object or a v1 flat list. The flat list is kept under
/// [`LEGACY_UNATTRIBUTED_VAULT_KEY`] so status still discloses it.
fn deserialize_vault_keyed_rows<'de, D, T>(
    deserializer: D,
) -> Result<BTreeMap<String, Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum VaultKeyedOrFlat<T> {
        Keyed(BTreeMap<String, Vec<T>>),
        Flat(Vec<T>),
    }

    match <VaultKeyedOrFlat<T> as serde::Deserialize>::deserialize(deserializer)? {
        VaultKeyedOrFlat::Keyed(rows) => Ok(rows),
        VaultKeyedOrFlat::Flat(rows) => {
            let mut keyed = BTreeMap::new();
            if !rows.is_empty() {
                keyed.insert(LEGACY_UNATTRIBUTED_VAULT_KEY.to_string(), rows);
            }
            Ok(keyed)
        }
    }
}

/// A per-vault map, or the previous database-wide bool. `true` stays visible
/// as truncation until a full index replaces the sidecar.
fn deserialize_truncation_bits<'de, D>(deserializer: D) -> Result<BTreeMap<String, bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum StoredBits {
        PerVault(BTreeMap<String, bool>),
        DatabaseWide(bool),
    }

    match <StoredBits as serde::Deserialize>::deserialize(deserializer)? {
        StoredBits::PerVault(bits) => Ok(bits),
        StoredBits::DatabaseWide(database_wide) => {
            let mut bits = BTreeMap::new();
            if database_wide {
                bits.insert(LEGACY_UNATTRIBUTED_VAULT_KEY.to_string(), true);
            }
            Ok(bits)
        }
    }
}

fn note_reader_limits(limits: crate::index_limits::NoteLimits) -> crate::index_limits::IndexLimits {
    limits.as_index_limits()
}

fn filesystem_note_reader(
    root: &Path,
    limits: crate::index_limits::NoteLimits,
) -> crate::content_reader::FilesystemReader {
    crate::content_reader::FilesystemReader::with_limits(root, note_reader_limits(limits))
        .with_skip_dirs(SKIP_DIRS)
}

/// Vault filesystem reader used by daemon-owned derivation/migration.
pub fn filesystem_vault_reader(
    root: &Path,
    limits: crate::index_limits::NoteLimits,
) -> crate::content_reader::FilesystemReader {
    filesystem_note_reader(root, limits)
}

fn near_limit_threshold(limit_bytes: u64) -> u64 {
    ((limit_bytes as f64) * NOTES_NEAR_SIZE_LIMIT_RATIO).ceil() as u64
}

fn oversized_skip(path: String, observed_bytes: u64, limit_bytes: u64) -> SkippedFile {
    SkippedFile {
        path,
        reason: format!("file exceeds {limit_bytes} bytes"),
        reason_code: SkipReasonCode::Oversized,
        observed_bytes: Some(observed_bytes),
        limit_bytes: Some(limit_bytes),
    }
}

fn maybe_near_limit(path: &str, size: u64, limit_bytes: u64) -> Option<NearLimitNote> {
    let threshold = near_limit_threshold(limit_bytes);
    if size > threshold && size <= limit_bytes {
        Some(NearLimitNote {
            path: path.to_string(),
            bytes: size,
        })
    } else {
        None
    }
}

fn vault_sidecar_key(vault_root: &Path) -> String {
    vault_root.to_string_lossy().into_owned()
}

fn insert_vault_rows<T>(map: &mut BTreeMap<String, Vec<T>>, key: String, rows: Vec<T>) {
    if rows.is_empty() {
        map.remove(&key);
    } else {
        map.insert(key, rows);
    }
}

/// nw-653: owed reconciliation entries go FIRST in that vault's list, so the
/// cap never cuts them; any stale mirror of them is replaced.
/// nw-664 review: only VAULT debt is mirrored. The code watcher's rows stay
/// under `reconciliation_pending` and are not "skipped notes".
fn merge_reconciliation_into_skipped(
    skipped: &mut BTreeMap<String, Vec<SkippedFile>>,
    reconciliation_pending: &BTreeMap<String, Vec<SkippedFile>>,
) {
    let mut keys: Vec<String> = skipped.keys().cloned().collect();
    for key in reconciliation_pending.keys() {
        if !is_code_watch_key(key) {
            keys.push(key.clone());
        }
    }
    keys.sort();
    keys.dedup();
    for key in keys {
        let owed = reconciliation_pending
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let mut rest = skipped.remove(&key).unwrap_or_default();
        {
            let owed_paths: HashSet<&str> = owed.iter().map(|file| file.path.as_str()).collect();
            rest.retain(|file| {
                !file.reason.starts_with(WATCH_RECONCILIATION_PENDING_REASON)
                    && !owed_paths.contains(file.path.as_str())
            });
        }
        rest.sort_by(|a, b| a.path.cmp(&b.path));
        rest.dedup_by(|a, b| a.path == b.path);
        let mut rows = owed;
        rows.append(&mut rest);
        insert_vault_rows(skipped, key, rows);
    }
}

fn truncate_vault_rows<T>(map: &mut BTreeMap<String, Vec<T>>) {
    for rows in map.values_mut() {
        if rows.len() > SKIPPED_NOTES_LIST_CAP {
            rows.truncate(SKIPPED_NOTES_LIST_CAP);
        }
    }
    map.retain(|_, rows| !rows.is_empty());
}

/// Record truncation from each vault's pre-cap length. `authoritative` is the
/// one vault this write re-derived in full: its bit follows that length and
/// can clear. Every other vault keeps its stored bit unless the rows this
/// write actually holds still run past the cap. An incremental merge that
/// only reloads the capped survivors never clears.
fn apply_truncation_bits<T>(
    bits: &mut BTreeMap<String, bool>,
    rows: &BTreeMap<String, Vec<T>>,
    authoritative: Option<&str>,
) {
    if let Some(key) = authoritative {
        let over = rows
            .get(key)
            .is_some_and(|vault_rows| vault_rows.len() > SKIPPED_NOTES_LIST_CAP);
        if over {
            bits.insert(key.to_string(), true);
        } else {
            bits.remove(key);
        }
    }
    for (key, vault_rows) in rows {
        if vault_rows.len() > SKIPPED_NOTES_LIST_CAP {
            bits.insert(key.clone(), true);
        }
    }
}

fn any_truncation_bit(bits: &BTreeMap<String, bool>) -> bool {
    bits.values().any(|bit| *bit)
}

#[allow(clippy::too_many_arguments)]
fn build_skipped_notes_sidecar(
    mut skipped: BTreeMap<String, Vec<SkippedFile>>,
    mut near: BTreeMap<String, Vec<NearLimitNote>>,
    unindexable_mtimes: std::collections::BTreeMap<String, String>,
    reconciliation_pending: std::collections::BTreeMap<String, Vec<SkippedFile>>,
    // nw-585: a parameter rather than a default, so no writer of this shared
    // sidecar can rebuild it and silently drop another route's disclosure.
    frontmatter_unparsed: std::collections::BTreeMap<String, String>,
    mut skipped_truncated: BTreeMap<String, bool>,
    mut near_limit_truncated: BTreeMap<String, bool>,
    authoritative_vault: Option<&str>,
) -> SkippedNotesSidecar {
    merge_reconciliation_into_skipped(&mut skipped, &reconciliation_pending);
    apply_truncation_bits(&mut skipped_truncated, &skipped, authoritative_vault);
    truncate_vault_rows(&mut skipped);
    for rows in near.values_mut() {
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        rows.dedup_by(|a, b| a.path == b.path);
    }
    apply_truncation_bits(&mut near_limit_truncated, &near, authoritative_vault);
    truncate_vault_rows(&mut near);
    SkippedNotesSidecar {
        version: SKIPPED_NOTES_SIDECAR_VERSION,
        skipped,
        notes_near_size_limit: near,
        skipped_truncated,
        near_limit_truncated,
        unindexable_mtimes,
        reconciliation_pending,
        frontmatter_unparsed,
    }
}

/// Record the ingest failures in `skipped` (vault-relative paths) with their
/// current mtimes, keyed by absolute path.
fn record_ingest_failures(
    map: &mut std::collections::BTreeMap<String, String>,
    vault_root: &Path,
    skipped: &[SkippedFile],
) {
    for file in skipped
        .iter()
        .filter(|file| is_ingest_failure(file.reason_code))
    {
        let abs = vault_root.join(&file.path);
        // nw-651 review: an unreadable-DIRECTORY row is a ReadError too, but
        // this map is per NOTE (startup drift looks notes up in it); a
        // directory entry would only outlive the directory's fix.
        if abs.is_dir() {
            continue;
        }
        if let Some(mtime) = file_mtime_string(&abs) {
            map.insert(abs.to_string_lossy().into_owned(), mtime);
        }
    }
}

/// Record `rows` (vault-relative paths) in the absolute-path keyed
/// [`SkippedNotesSidecar::frontmatter_unparsed`] map (nw-585).
fn record_frontmatter_unparsed(
    map: &mut std::collections::BTreeMap<String, String>,
    vault_root: &Path,
    rows: &[SkippedFile],
) {
    for row in rows {
        map.insert(
            vault_root.join(&row.path).to_string_lossy().into_owned(),
            row.reason.clone(),
        );
    }
}

/// nw-585: the disclosure row for a note whose frontmatter would not parse,
/// or `None`. ONE builder for both vault parse sites (the full index and the
/// `--since` / watcher route), so the two cannot word or classify it apart.
fn frontmatter_unparsed_row(rel_path: &str, parsed: &ParsedNote) -> Option<SkippedFile> {
    let error = parsed.frontmatter_error.as_deref()?;
    tracing::warn!("frontmatter parse warning for {rel_path}: {error}");
    Some(SkippedFile::new(
        rel_path,
        SkipReasonCode::ParseError,
        format!("{FRONTMATTER_UNPARSED_REASON} ({error})"),
    ))
}

/// nw-651 review: serialises every load-modify-write of the skipped-notes
/// sidecar in this process. The sidecar is shared by every vault in the
/// database and every vault watcher starts at once, so unserialised
/// read-modify-writes dropped each other's `reconciliation_pending` and
/// `unindexable_mtimes`. ONE lock for every database: contention is a few
/// small JSON writes. It does NOT serialise another PROCESS: a direct-mode
/// CLI index racing the daemon can still lose one side's update (never tear
/// the file — writes are atomic renames); the next write of that vault
/// re-derives its rows.
static SKIPPED_NOTES_SIDECAR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Load, change and persist the sidecar under [`SKIPPED_NOTES_SIDECAR_LOCK`].
/// `update` returns `None` to leave the file untouched.
fn update_skipped_notes_sidecar(
    db_path: &Path,
    update: impl FnOnce(SkippedNotesSidecar) -> Option<SkippedNotesSidecar>,
) {
    let _guard = SKIPPED_NOTES_SIDECAR_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sidecar) = update(load_skipped_notes_sidecar(db_path)) {
        persist_skipped_notes_sidecar(db_path, &sidecar);
    }
}

/// Written by temp file + rename, so a concurrent reader never sees a torn
/// file — which it would parse as EMPTY and could write back.
fn persist_skipped_notes_sidecar(db_path: &Path, sidecar: &SkippedNotesSidecar) {
    let path = crate::sidecar_path(db_path, SKIPPED_NOTES_SIDECAR_SUFFIX);
    #[cfg(test)]
    sidecar_persist_probe::record(&path);
    match serde_json::to_vec_pretty(sidecar) {
        Ok(json) => {
            if let Err(error) =
                nestweaver_store::durable_sidecar::atomic_replace_file(&path, |file| {
                    std::io::Write::write_all(file, &json)
                })
            {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "failed to write skipped-notes sidecar"
                );
            }
        }
        Err(error) => tracing::warn!("failed to serialize skipped-notes sidecar: {error}"),
    }
}

/// Test probe: how many times each sidecar file was replaced in this process.
#[cfg(test)]
pub(crate) mod sidecar_persist_probe {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static COUNTS: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);

    pub(super) fn record(path: &Path) {
        let mut counts = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
        *counts
            .get_or_insert_with(HashMap::new)
            .entry(path.to_path_buf())
            .or_default() += 1;
    }

    pub(crate) fn count(db_path: &Path) -> usize {
        let path = crate::sidecar_path(db_path, super::SKIPPED_NOTES_SIDECAR_SUFFIX);
        let counts = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
        counts
            .as_ref()
            .and_then(|map| map.get(&path))
            .copied()
            .unwrap_or(0)
    }
}

fn persist_skipped_notes_replace(
    db_path: Option<&Path>,
    vault_root: &Path,
    skipped: &[SkippedFile],
    near: &[NearLimitNote],
    frontmatter_unparsed: &[SkippedFile],
) {
    let Some(db_path) = db_path else {
        return;
    };
    // A full index re-derives this vault's failures; other vaults' entries
    // are not its to drop, and owed watcher reconciliation is the watcher's
    // to clear.
    let key = vault_sidecar_key(vault_root);
    update_skipped_notes_sidecar(db_path, |mut existing| {
        existing.skipped.remove(LEGACY_UNATTRIBUTED_VAULT_KEY);
        existing
            .notes_near_size_limit
            .remove(LEGACY_UNATTRIBUTED_VAULT_KEY);
        existing
            .skipped_truncated
            .remove(LEGACY_UNATTRIBUTED_VAULT_KEY);
        existing
            .near_limit_truncated
            .remove(LEGACY_UNATTRIBUTED_VAULT_KEY);
        existing
            .unindexable_mtimes
            .retain(|path, _| !Path::new(path).starts_with(vault_root));
        record_ingest_failures(&mut existing.unindexable_mtimes, vault_root, skipped);
        existing
            .frontmatter_unparsed
            .retain(|path, _| !Path::new(path).starts_with(vault_root));
        record_frontmatter_unparsed(
            &mut existing.frontmatter_unparsed,
            vault_root,
            frontmatter_unparsed,
        );
        insert_vault_rows(&mut existing.skipped, key.clone(), skipped.to_vec());
        insert_vault_rows(
            &mut existing.notes_near_size_limit,
            key.clone(),
            near.to_vec(),
        );
        Some(build_skipped_notes_sidecar(
            existing.skipped,
            existing.notes_near_size_limit,
            existing.unindexable_mtimes,
            existing.reconciliation_pending,
            existing.frontmatter_unparsed,
            existing.skipped_truncated,
            existing.near_limit_truncated,
            Some(&key),
        ))
    });
}

fn persist_skipped_notes_merge(
    db_path: Option<&Path>,
    vault_root: &Path,
    touched_paths: &[String],
    skipped: &[SkippedFile],
    near: &[NearLimitNote],
    frontmatter_unparsed: &[SkippedFile],
) {
    let Some(db_path) = db_path else {
        return;
    };
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        for path in touched_paths {
            sidecar
                .unindexable_mtimes
                .remove(&*vault_root.join(path).to_string_lossy());
        }
        // nw-651 review: entries an older build recorded for directories.
        sidecar.unindexable_mtimes.retain(|path, _| {
            !(Path::new(path).starts_with(vault_root) && Path::new(path).is_dir())
        });
        record_ingest_failures(&mut sidecar.unindexable_mtimes, vault_root, skipped);
        // nw-585: a re-parsed note's entry is re-derived below (so a fixed
        // note clears), and one whose file is gone leaves with it -- this
        // route may not see a deletion as a touched path.
        for path in touched_paths {
            sidecar
                .frontmatter_unparsed
                .remove(&*vault_root.join(path).to_string_lossy());
        }
        sidecar
            .frontmatter_unparsed
            .retain(|path, _| !Path::new(path).starts_with(vault_root) || Path::new(path).exists());
        record_frontmatter_unparsed(
            &mut sidecar.frontmatter_unparsed,
            vault_root,
            frontmatter_unparsed,
        );
        let touched: HashSet<&str> = touched_paths.iter().map(String::as_str).collect();
        // nw-651 review: this route WALKS the whole vault too, and every row the
        // walk produces (an unreadable or pruned directory, an ignore file it
        // could not apply) is in `skipped` again when it still holds. Keeping the
        // old ones kept a directory "unreadable" in `brain status` after its
        // permissions were fixed, until the next full index. Only this vault's
        // key is edited; another vault's rows share the file and stay.
        let key = vault_sidecar_key(vault_root);
        let mut skipped_rows = sidecar.skipped.remove(&key).unwrap_or_default();
        skipped_rows.retain(|file| {
            !touched.contains(file.path.as_str())
                && !is_walk_row(vault_root, file)
                && !is_replaced_symlink_row(vault_root, file)
        });
        skipped_rows.extend(skipped.iter().cloned());
        insert_vault_rows(&mut sidecar.skipped, key.clone(), skipped_rows);
        let mut near_rows = sidecar
            .notes_near_size_limit
            .remove(&key)
            .unwrap_or_default();
        near_rows.retain(|note| !touched.contains(note.path.as_str()));
        near_rows.extend(near.iter().cloned());
        insert_vault_rows(&mut sidecar.notes_near_size_limit, key, near_rows);
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// Whether a sidecar row came from the vault WALK rather than from reading a
/// note: `.` (an unplaced walk error), a path that is a directory in this
/// vault, or an ignore-file row. Called with this vault's own rows. (A
/// directory that has since been DELETED is not recognised and keeps its row
/// until the next full index.)
fn is_walk_row(vault_root: &Path, file: &SkippedFile) -> bool {
    // A symlink row is not a walk row even when the link resolves to a
    // directory: an incremental watcher batch does not re-walk, so dropping
    // it here erased the disclosure until the next full refresh.
    if is_symlink_row(file) {
        return false;
    }
    file.path == "."
        || file
            .reason
            .starts_with(crate::index::IGNORE_FILE_ROW_PREFIX)
        || vault_root.join(&file.path).is_dir()
}

fn is_symlink_row(file: &SkippedFile) -> bool {
    file.reason.starts_with(crate::index::SYMLINK_ROW_PREFIX)
}

/// A symlink row whose path in THIS vault now holds something that is not a
/// symlink (the link was replaced by a real note or directory). A path that
/// holds nothing here keeps its row: rows are vault-relative and may belong
/// to another vault; a deleted link's row is dropped by the watcher event
/// that saw it go ([`forget_symlink_rows`]) or by the next full refresh.
fn is_replaced_symlink_row(vault_root: &Path, file: &SkippedFile) -> bool {
    is_symlink_row(file)
        && std::fs::symlink_metadata(vault_root.join(&file.path))
            .is_ok_and(|meta| !meta.file_type().is_symlink())
}

/// Drop the symlink rows at `paths` (vault-relative): watcher events showed
/// no symlink there any more.
fn forget_symlink_rows(db_path: Option<&Path>, vault_root: &Path, paths: &[String]) {
    let Some(db_path) = db_path.filter(|_| !paths.is_empty()) else {
        return;
    };
    let key = vault_sidecar_key(vault_root);
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let remove_key = {
            let rows = sidecar.skipped.get_mut(&key)?;
            let before = rows.len();
            rows.retain(|file| !(is_symlink_row(file) && paths.contains(&file.path)));
            if rows.len() == before {
                return None;
            }
            rows.is_empty()
        };
        if remove_key {
            sidecar.skipped.remove(&key);
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-653: reason prefix of the entries that disclose a watcher startup
/// reconciliation still owed (see
/// [`SkippedNotesSidecar::reconciliation_pending`]). nw-664: shared by the
/// brain and code watchers; the full reason names which one and why
/// (`...: code watcher startup reconciliation failed; retrying (...)`).
pub const WATCH_RECONCILIATION_PENDING_REASON: &str = "not yet reconciled into the graph";

/// nw-585: reason of a note indexed WITHOUT its frontmatter because the YAML
/// would not parse (see [`SkippedNotesSidecar::frontmatter_unparsed`]).
pub const FRONTMATTER_UNPARSED_REASON: &str =
    "frontmatter could not be parsed; indexed without frontmatter";

/// nw-664 review: key prefix of the CODE watcher's entries in the shared
/// `reconciliation_pending` and `unindexable_mtimes` maps. A vault and a repo
/// may share a root (or nest), and unprefixed keys let one watcher's success
/// clear the other's debt and a repo removal wipe a nested vault's mtimes.
/// Vault keys stay bare absolute paths, so sidecars written before this read
/// unchanged; a `code:` key never equals, nor `Path::starts_with`, an
/// absolute path, so no vault rule can match it by accident.
const CODE_WATCH_KEY_PREFIX: &str = "code:";

/// The shared-sidecar key of the code watcher's entry for `path` (a repo root
/// in `reconciliation_pending`, a source in `unindexable_mtimes`).
pub fn code_watch_key(path: &Path) -> String {
    format!("{CODE_WATCH_KEY_PREFIX}{}", path.to_string_lossy())
}

fn is_code_watch_key(key: &str) -> bool {
    key.starts_with(CODE_WATCH_KEY_PREFIX)
}

/// nw-653: set `vault_root`'s startup reconciliation debt to `paths`
/// (absolute; the vault root itself for an uncomputable drift) when `error` is
/// `Some`, or clear it when `None`. Every attempt describes the vault's whole
/// debt, so it REPLACES the vault's previous entries; other vaults' entries
/// are never touched.
pub(crate) fn record_vault_reconciliation_debt(
    db_path: Option<&Path>,
    vault_root: &Path,
    paths: &[PathBuf],
    error: Option<&str>,
) {
    let Some(db_path) = db_path else {
        return;
    };
    let owed = match error {
        Some(error) => {
            let reason = format!(
                "{WATCH_RECONCILIATION_PENDING_REASON}: brain watcher startup reconciliation \
                 failed; retrying ({error})"
            );
            paths
                .iter()
                .map(|path| {
                    SkippedFile::new(
                        path.to_string_lossy().into_owned(),
                        SkipReasonCode::Other,
                        reason.clone(),
                    )
                })
                .collect()
        }
        None => Vec::new(),
    };
    replace_reconciliation_debt(db_path, vault_root.to_string_lossy().into_owned(), owed);
}

/// The skipped-notes rows for directories the watcher could not subscribe to.
/// One builder for the startup disclosure and for the batch merge (nw-1145),
/// so the two can never word the same row differently.
pub(crate) fn unwatchable_dir_rows(
    vault_root: &Path,
    ignore_set: &GlobSet,
    dirs: &[(PathBuf, String)],
) -> Vec<SkippedFile> {
    dirs
        .iter()
        .filter_map(|(dir, detail)| {
            if detail == crate::watch_tree::WATCH_LIMIT_DETAIL {
                return Some(SkippedFile::new(
                    ".".to_string(), SkipReasonCode::ReadError,
                    format!("vault watcher: {detail}"),
                ));
            }
            let rel = dir
                .strip_prefix(vault_root)
                .ok()?
                .to_string_lossy()
                .into_owned();
            if !rel.is_empty() && brainignore_covers_dir(&rel, ignore_set) {
                return None;
            }
            let rel = if rel.is_empty() { ".".to_string() } else { rel };
            let remedy = if detail.to_lowercase().contains("permission denied") {
                format!("check permissions (e.g. chmod -R u+rX {rel})")
            } else {
                "resolve the reported operating system error".to_string()
            };
            Some(SkippedFile::new(rel, SkipReasonCode::ReadError,
                format!("vault watcher could not watch directory ({detail}); edits beneath it are not seen live; {remedy} and restart the watcher")))
        })
        .collect()
}

/// nw-651 on Linux: disclose the vault directories the brain watcher could
/// not subscribe to (see `watch_tree`) as the SAME unreadable-directory row
/// the vault walk writes (`disclose_pruned_dir`), merged into `skipped` for
/// `vault_root`. inotify cannot watch exactly the directories the walk cannot
/// read, so this is the row the next refresh re-derives anyway; writing it at
/// startup means it is disclosed even when no batch runs. A walk that reads
/// the directory again drops it like any other walk row (`is_walk_row`).
/// `.brainignore` wins, as it does for the walk.
pub(crate) fn disclose_unwatchable_vault_dirs(
    db_path: Option<&Path>,
    vault_root: &Path,
    ignore_set: &GlobSet,
    dirs: &[(PathBuf, String)],
) {
    let Some(db_path) = db_path else {
        return;
    };
    let rows = unwatchable_dir_rows(vault_root, ignore_set, dirs);
    let key = vault_sidecar_key(vault_root);
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        {
            let entry = sidecar.skipped.entry(key).or_default();
            let mut before = entry.clone();
            before.sort_by(|a, b| a.path.cmp(&b.path));
            entry.retain(|file| {
                !file
                    .reason
                    .starts_with("vault watcher: inotify watch limit reached")
                    && !file
                        .reason
                        .starts_with("vault watcher could not watch directory (")
                    && !rows.iter().any(|row| row.path == file.path)
            });
            entry.extend(rows.iter().cloned());
            entry.sort_by(|a, b| a.path.cmp(&b.path));
            // nw-1145: the batch merge already wrote these rows; replacing
            // the whole sidecar (two fsyncs) to say the same thing is waste.
            if serde_json::to_value(&*entry).ok() == serde_json::to_value(&before).ok() {
                return None;
            }
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-666: how a startup-walk row begins. Also how a later startup walk
/// recognises (and prunes) the rows an earlier one wrote.
const STARTUP_UNREADABLE_PREFIX: &str = "could not read directory at startup";

/// nw-666: the rows for the directories the startup drift walk could not read,
/// for platforms whose watcher subscribes at the vault root and so never
/// reports them. `unreadable` is vault-relative (`.` when unknown).
/// `.brainignore` wins, as it does for the walk.
pub(crate) fn startup_unreadable_dir_rows(
    ignore_set: &GlobSet,
    unreadable: &[crate::content_reader::SkippedDir],
) -> Vec<SkippedFile> {
    unreadable
        .iter()
        .filter_map(|dir| {
            let rel = if dir.path.is_empty() { "." } else { &dir.path };
            let detail = dir.detail.as_deref().unwrap_or("operating system error");
            if rel != "." && brainignore_covers_dir(rel, ignore_set) {
                return None;
            }
            Some(SkippedFile::new(
                rel.to_string(),
                SkipReasonCode::ReadError,
                format!(
                    "{STARTUP_UNREADABLE_PREFIX}: {detail}; notes under it were kept as last indexed"
                ),
            ))
        })
        .collect()
}

/// nw-666: write the startup walk's unreadable-directory `rows` into the
/// sidecar for `vault_root`. A row already present for the same
/// `(path, reason code)` is kept as is, so where the watcher subscription
/// disclosed the same directory too (Linux) the vault holds exactly one row.
/// A complete startup walk also prunes this source's earlier rows for
/// directories it now reads, so a restart after the permission was fixed
/// clears them.
pub(crate) fn disclose_startup_unreadable_dirs(
    db_path: Option<&Path>,
    vault_root: &Path,
    rows: &[SkippedFile],
) {
    let Some(db_path) = db_path else {
        return;
    };
    let key = vault_sidecar_key(vault_root);
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        {
            let entry = sidecar.skipped.entry(key).or_default();
            let before = entry.len();
            entry.retain(|file| {
                !file.reason.starts_with(STARTUP_UNREADABLE_PREFIX)
                    || rows
                        .iter()
                        .any(|row| row.path == file.path && row.reason == file.reason)
            });
            let mut changed = entry.len() != before;
            for row in rows {
                if !entry
                    .iter()
                    .any(|file| file.path == row.path && file.reason_code == row.reason_code)
                {
                    entry.push(row.clone());
                    changed = true;
                }
            }
            if !changed {
                return None;
            }
            entry.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// Find the first link below the vault root without following it, including
/// when the event names a file beneath a linked directory.
pub(crate) fn watched_symlink(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return None;
        }
        current.push(component);
        if crate::content_reader::path_is_unfollowed_symlink(&current) {
            return Some(current);
        }
    }
    None
}

pub(crate) fn disclose_watched_symlinks(db_path: &Path, root: &Path, links: &[PathBuf]) {
    let rows: Vec<_> = links
        .iter()
        .filter_map(|link| {
            let relative = link.strip_prefix(root).ok()?;
            crate::index::disclose_pruned_dir(
                crate::content_reader::symlink_row(link, relative),
                crate::index::SkipDirCaller::Vault,
            )
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let key = vault_sidecar_key(root);
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let entry = sidecar.skipped.entry(key).or_default();
        entry.retain(|file| !rows.iter().any(|row| row.path == file.path));
        entry.extend(rows.iter().cloned());
        entry.sort_by(|a, b| a.path.cmp(&b.path));
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-0rmg: disclose that the brain watcher could not reach the vault root
/// (a directory above it refuses search, or another error) and kept the
/// batch's notes owed. The same `.` row [`refresh_watched_paths`] writes when
/// the root refuses search, so the batch that lands once the root is
/// reachable again drops it as a walk row (`is_walk_row`).
pub(crate) fn disclose_unreachable_vault_root(
    db_path: Option<&Path>,
    vault_root: &Path,
    detail: &str,
) {
    let Some(db_path) = db_path else {
        return;
    };
    let Some(row) = crate::index::disclose_pruned_dir(
        crate::content_reader::SkippedDir {
            path: ".".to_string(),
            reason: crate::content_reader::UNSEARCHABLE_WATCHED_DIR_REASON.to_string(),
            matched_pattern: None,
            detail: Some(detail.to_string()),
        },
        crate::index::SkipDirCaller::Vault,
    ) else {
        return;
    };
    let key = vault_sidecar_key(vault_root);
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        {
            let entry = sidecar.skipped.entry(key).or_default();
            if entry
                .iter()
                .any(|file| file.path == row.path && file.reason == row.reason)
            {
                return None;
            }
            entry.retain(|file| file.path != row.path);
            entry.push(row);
            entry.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-668: disclose vault notes whose TEXT committed but whose code links
/// (cross-domain edges) did not, and which the watcher is retrying. Same
/// `WATCH_RECONCILIATION_PENDING_REASON` prefix as a startup reconciliation —
/// both are "not yet reconciled into the graph" — but its own wording, since
/// nothing about startup failed. With `replace_existing` this is the vault's
/// whole debt (a replay that described all of it); otherwise the rows for
/// `paths` are replaced and every other row, e.g. an owed startup replay's,
/// is kept.
#[cfg(test)]
pub(crate) fn record_vault_link_debt(
    db_path: Option<&Path>,
    vault_root: &Path,
    paths: &[PathBuf],
    error: &str,
    replace_existing: bool,
) {
    record_vault_owed_paths(
        db_path,
        vault_root,
        paths,
        error,
        replace_existing,
        OWED_CODE_LINKS,
    );
}

/// What a [`record_vault_link_debt`] row says is owed.
pub(crate) const OWED_CODE_LINKS: &str = "brain watcher code links not yet written";

/// V1: what a row says when a watched batch stopped part way on a
/// write-transaction collision that outlasted every retry.
pub(crate) const OWED_BATCH_COLLISION: &str = "brain watcher batch stopped part way (another \
     writer held the write transaction past every retry); the notes are replayed";

/// nw-666: what a row says when a watched note could not be stat-ed (its
/// directory lost search permission). The note stays indexed and owed.
pub(crate) const OWED_UNREADABLE_NOTE: &str = "brain watcher could not read the note \
     (permission denied or similar); the note is kept and replayed";

/// Record `paths` as owed a replay, saying `subject` is what is owed.
pub(crate) fn record_vault_owed_paths(
    db_path: Option<&Path>,
    vault_root: &Path,
    paths: &[PathBuf],
    error: &str,
    replace_existing: bool,
    subject: &str,
) {
    let Some(db_path) = db_path else {
        return;
    };
    let reason = format!("{WATCH_RECONCILIATION_PENDING_REASON}: {subject}; retrying ({error})");
    let owed_paths: HashSet<String> = paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let key = vault_root.to_string_lossy().into_owned();
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let mut owed = if replace_existing {
            Vec::new()
        } else {
            sidecar
                .reconciliation_pending
                .remove(&key)
                .unwrap_or_default()
        };
        owed.retain(|row| !owed_paths.contains(&row.path));
        owed.extend(
            owed_paths
                .iter()
                .map(|path| SkippedFile::new(path.clone(), SkipReasonCode::Other, reason.clone())),
        );
        owed.sort_by(|a, b| a.path.cmp(&b.path));
        sidecar.reconciliation_pending.insert(key, owed);
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// Marks the row [`record_vault_index_interrupted`] writes, so
/// [`clear_vault_index_interrupted`] removes only its own row.
const VAULT_INDEX_INTERRUPTED_MARKER: &str = "full vault index did not finish";

/// A full vault index replaces the vault's graph in one transaction, but the
/// search index is rebuilt from the note bodies ON DISK. A process killed
/// between the scan and that commit left the graph at its old state while
/// search could already return the new text, and `brain status` read
/// current. This row, written durably before the graph write, survives that
/// death: `brain status` lists it under `reconciliation_pending` until a full
/// index of the vault lands (or a brain watcher's startup reconciliation,
/// which replays the disk-vs-graph drift, replaces the vault's debt).
pub(crate) fn record_vault_index_interrupted(db_path: Option<&Path>, vault_root: &Path) {
    let Some(db_path) = db_path else {
        return;
    };
    let path = vault_root.to_string_lossy().into_owned();
    let reason = format!(
        "{WATCH_RECONCILIATION_PENDING_REASON}: {VAULT_INDEX_INTERRUPTED_MARKER}; the graph may \
         predate the notes on disk while search already shows their new text."
    );
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let owed = sidecar
            .reconciliation_pending
            .entry(path.clone())
            .or_default();
        owed.retain(|row| !row.reason.contains(VAULT_INDEX_INTERRUPTED_MARKER));
        owed.push(SkippedFile::new(
            path.clone(),
            SkipReasonCode::Other,
            reason,
        ));
        owed.sort_by(|a, b| a.path.cmp(&b.path));
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// Retire [`record_vault_index_interrupted`]'s row once a full index of the
/// vault has committed. Other owed rows stay.
pub(crate) fn clear_vault_index_interrupted(db_path: Option<&Path>, vault_root: &Path) {
    let Some(db_path) = db_path else {
        return;
    };
    let key = vault_root.to_string_lossy().into_owned();
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let owed = sidecar.reconciliation_pending.get_mut(&key)?;
        let before = owed.len();
        owed.retain(|row| !row.reason.contains(VAULT_INDEX_INTERRUPTED_MARKER));
        if owed.len() == before {
            return None;
        }
        if owed.is_empty() {
            sidecar.reconciliation_pending.remove(&key);
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// V1: marks the rows [`record_vault_wikilink_debt`] writes, so
/// [`clear_vault_wikilink_debt`] removes only its own rows and never another
/// reason's (owed code links, an owed startup replay).
const WATCHED_WIKILINK_DEBT_MARKER: &str = "brain watcher wikilinks not yet rebuilt";

/// V1: a watched batch commits per-note transactions, so a failure between
/// them can leave a note with its new sections and without its links. Every
/// changed note and every link-rebuild source is recorded as owed BEFORE the
/// first destructive write; startup replays owed paths and `brain status`
/// discloses them. A path that already has an owed row keeps it.
pub(crate) fn record_vault_wikilink_debt(
    db_path: Option<&Path>,
    vault_root: &Path,
    paths: &[PathBuf],
) {
    let Some(db_path) = db_path else {
        return;
    };
    if paths.is_empty() {
        return;
    }
    let reason = format!(
        "{WATCH_RECONCILIATION_PENDING_REASON}: {WATCHED_WIKILINK_DEBT_MARKER}; replayed on \
         the next watcher retry or start"
    );
    let key = vault_root.to_string_lossy().into_owned();
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let mut owed = sidecar
            .reconciliation_pending
            .remove(&key)
            .unwrap_or_default();
        let before = owed.len();
        for path in paths {
            let path = path.to_string_lossy().into_owned();
            if !owed.iter().any(|row| row.path == path) {
                owed.push(SkippedFile::new(
                    path,
                    SkipReasonCode::Other,
                    reason.clone(),
                ));
            }
        }
        let changed = owed.len() != before;
        owed.sort_by(|a, b| a.path.cmp(&b.path));
        sidecar.reconciliation_pending.insert(key, owed);
        changed.then(|| {
            build_skipped_notes_sidecar(
                sidecar.skipped,
                sidecar.notes_near_size_limit,
                sidecar.unindexable_mtimes,
                sidecar.reconciliation_pending,
                sidecar.frontmatter_unparsed,
                sidecar.skipped_truncated,
                sidecar.near_limit_truncated,
                None,
            )
        })
    });
}

/// V1: settle the rows [`record_vault_wikilink_debt`] wrote for `paths`, once
/// the batch's link loop has completed. Other reasons' rows stay.
pub(crate) fn clear_vault_wikilink_debt(
    db_path: Option<&Path>,
    vault_root: &Path,
    paths: &[PathBuf],
) {
    let Some(db_path) = db_path else {
        return;
    };
    if paths.is_empty() {
        return;
    }
    let key = vault_root.to_string_lossy().into_owned();
    let settled: HashSet<String> = paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let entries = sidecar.reconciliation_pending.get_mut(&key)?;
        let before = entries.len();
        entries.retain(|row| {
            !(settled.contains(&row.path) && row.reason.contains(WATCHED_WIKILINK_DEBT_MARKER))
        });
        if entries.len() == before {
            return None;
        }
        if entries.is_empty() {
            sidecar.reconciliation_pending.remove(&key);
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-664: set the CODE watcher's reconciliation debt for `repo_root` to
/// `owed` (absolute paths, reasons built by the watcher; empty clears it).
/// Namespaced apart from any vault at the same root.
pub(crate) fn record_code_reconciliation_debt(
    db_path: &Path,
    repo_root: &Path,
    owed: Vec<SkippedFile>,
) {
    replace_reconciliation_debt(db_path, code_watch_key(repo_root), owed);
}

/// Marks the code watcher's rows for directories its filesystem subscription
/// could not cover (`watch_tree`), so they can be replaced on their own.
pub(crate) const CODE_UNWATCHED_DIR_MARKER: &str = "code watcher cannot watch this directory";

/// nw-651 on Linux: replace ONLY the code watcher's unwatched-directory rows
/// (those carrying [`CODE_UNWATCHED_DIR_MARKER`]) for `repo_root` with `rows`,
/// keeping every other debt row — the startup reconciliation re-derives
/// those itself, and a subscription change must not wipe them first. No
/// write when nothing changes.
pub(crate) fn record_code_unwatched_dirs(
    db_path: &Path,
    repo_root: &Path,
    mut rows: Vec<SkippedFile>,
) {
    let key = code_watch_key(repo_root);
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let existing = sidecar
            .reconciliation_pending
            .remove(&key)
            .unwrap_or_default();
        let (mut previous, mut kept): (Vec<SkippedFile>, Vec<SkippedFile>) = existing
            .into_iter()
            .partition(|file| file.reason.contains(CODE_UNWATCHED_DIR_MARKER));
        previous.sort_by(|a, b| a.path.cmp(&b.path));
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        let unchanged = previous.len() == rows.len()
            && previous
                .iter()
                .zip(&rows)
                .all(|(a, b)| a.path == b.path && a.reason == b.reason);
        if unchanged {
            return None;
        }
        kept.extend(rows);
        if !kept.is_empty() {
            kept.sort_by(|a, b| a.path.cmp(&b.path));
            sidecar.reconciliation_pending.insert(key, kept);
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// Replace one root's whole debt: every attempt describes it in full.
fn replace_reconciliation_debt(db_path: &Path, key: String, mut owed: Vec<SkippedFile>) {
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        if owed.is_empty() {
            sidecar.reconciliation_pending.remove(&key)?;
        } else {
            owed.sort_by(|a, b| a.path.cmp(&b.path));
            sidecar.reconciliation_pending.insert(key, owed);
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-664 review: drop the code watcher's debt entries for `paths` (and
/// anything under them) once a live batch has published them — read or
/// deleted — so a "could not read" or owed entry does not outlive the
/// problem until the next restart. Other entries, and other roots, stay.
pub(crate) fn clear_code_reconciliation_paths(db_path: &Path, repo_root: &Path, paths: &[PathBuf]) {
    if !paths.is_empty() {
        clear_reconciliation_paths(db_path, code_watch_key(repo_root), |owed| {
            paths.iter().any(|landed| owed.starts_with(landed))
        });
    }
}

/// Settle exactly the notes whose text and code links landed. A path ending
/// in `.md` can also be a directory. Its own settlement cannot settle a note
/// below it, and the vault-root entry records a separate drift failure.
pub(crate) fn clear_vault_reconciliation_paths(
    db_path: &Path,
    vault_root: &Path,
    paths: &[PathBuf],
) {
    if paths.is_empty() {
        return;
    }
    let landed: HashSet<_> = paths.iter().map(PathBuf::as_path).collect();
    clear_reconciliation_paths(db_path, vault_root.to_string_lossy().into_owned(), |owed| {
        owed != vault_root && landed.contains(owed)
    });
}

/// One implementation behind both watchers' clears.
fn clear_reconciliation_paths(db_path: &Path, key: String, matches: impl Fn(&Path) -> bool) {
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let entries = sidecar.reconciliation_pending.get_mut(&key)?;
        let before = entries.len();
        entries.retain(|file| !matches(Path::new(&file.path)));
        if entries.len() == before {
            return None;
        }
        if entries.is_empty() {
            sidecar.reconciliation_pending.remove(&key);
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-668: the notes `vault_root`'s persisted reconciliation debt still owes
/// (absolute paths; the vault-root entry itself excluded). Startup replays
/// them on top of the disk-vs-graph drift, which cannot see a note whose
/// text landed but whose code links did not — without this a restart would
/// clear that debt unpaid.
pub(crate) fn vault_owed_note_paths(db_path: &Path, vault_root: &Path) -> Vec<PathBuf> {
    load_skipped_notes_sidecar(db_path)
        .reconciliation_pending
        .remove(&vault_root.to_string_lossy().into_owned())
        .unwrap_or_default()
        .into_iter()
        .map(|file| PathBuf::from(file.path))
        .filter(|path| path != vault_root && path.starts_with(vault_root))
        .collect()
}

/// nw-664: the CODE watcher's unindexable-source memory: absolute path ->
/// the `<mtime_nanos>:<size>` stamp at which no watcher batch could graph it
/// (unparsable, binary). Nanoseconds plus size, not the vault's whole-second
/// string, so a fixed file restored within the same second (`rsync -a`,
/// `tar x`) is retried.
pub(crate) fn load_code_unindexable_stamps(
    db_path: &Path,
) -> std::collections::HashMap<PathBuf, String> {
    load_skipped_notes_sidecar(db_path)
        .unindexable_mtimes
        .into_iter()
        .filter_map(|(key, stamp)| {
            key.strip_prefix(CODE_WATCH_KEY_PREFIX)
                .map(|path| (PathBuf::from(path), stamp))
        })
        .collect()
}

/// nw-664: forget the memory of every path in `forget`, then remember each
/// `(path, stamp)` in `remember`. See [`load_code_unindexable_stamps`].
pub(crate) fn record_code_unindexable_stamps(
    db_path: &Path,
    forget: &[PathBuf],
    remember: &[(PathBuf, String)],
) {
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let before = sidecar.unindexable_mtimes.clone();
        for path in forget {
            sidecar.unindexable_mtimes.remove(&code_watch_key(path));
        }
        for (path, stamp) in remember {
            sidecar
                .unindexable_mtimes
                .insert(code_watch_key(path), stamp.clone());
        }
        if sidecar.unindexable_mtimes == before {
            return None;
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-653 review: forget a REMOVED vault's entries in the shared sidecar —
/// its owed startup reconciliation, its unindexable-note mtimes, and its
/// skipped and near-size rows. The maps are keyed by absolute vault root, so
/// they are unambiguously this vault's. Without this, `brain status` reported
/// debt and size disclosure for a vault that no longer exists. Other vaults'
/// entries are untouched. Called by the daemon's `remove_vault` and
/// `prune_stale`.
pub fn forget_vault_skipped_notes(db_path: &Path, vault_root: &Path) {
    if let Err(error) = crate::lossy_notes::forget_vault(db_path, vault_root) {
        tracing::warn!(%error, vault = %vault_root.display(), "failed to remove vault decode-quality observations");
    }
    update_skipped_notes_sidecar(db_path, |mut sidecar| {
        let before = (
            sidecar.reconciliation_pending.len(),
            sidecar.unindexable_mtimes.len(),
            sidecar.frontmatter_unparsed.len(),
            sidecar.skipped.len(),
            sidecar.notes_near_size_limit.len(),
            sidecar.skipped_truncated.len(),
            sidecar.near_limit_truncated.len(),
        );
        sidecar
            .reconciliation_pending
            .retain(|root, _| Path::new(root) != vault_root);
        sidecar
            .unindexable_mtimes
            .retain(|path, _| !Path::new(path).starts_with(vault_root));
        sidecar
            .frontmatter_unparsed
            .retain(|path, _| !Path::new(path).starts_with(vault_root));
        sidecar
            .skipped
            .retain(|root, _| Path::new(root) != vault_root);
        sidecar
            .notes_near_size_limit
            .retain(|root, _| Path::new(root) != vault_root);
        sidecar
            .skipped_truncated
            .retain(|root, _| Path::new(root) != vault_root);
        sidecar
            .near_limit_truncated
            .retain(|root, _| Path::new(root) != vault_root);
        let after = (
            sidecar.reconciliation_pending.len(),
            sidecar.unindexable_mtimes.len(),
            sidecar.frontmatter_unparsed.len(),
            sidecar.skipped.len(),
            sidecar.notes_near_size_limit.len(),
            sidecar.skipped_truncated.len(),
            sidecar.near_limit_truncated.len(),
        );
        if after == before {
            return None;
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            sidecar.unindexable_mtimes,
            sidecar.reconciliation_pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// nw-664: forget a REMOVED repo's code-watcher entries in the shared
/// sidecar — its owed startup reconciliation and its unindexable-source
/// stamps, both under the `code:` namespace, so a vault at or under the same
/// root keeps its own. Called by the daemon's `remove_repo` and `prune_stale`.
pub fn forget_repo_watch_state(db_path: &Path, repo_root: &Path) {
    update_skipped_notes_sidecar(db_path, |sidecar| {
        let mut pending = sidecar.reconciliation_pending;
        let mut unindexable = sidecar.unindexable_mtimes;
        let (pending_before, unindexable_before) = (pending.len(), unindexable.len());
        pending.remove(&code_watch_key(repo_root));
        unindexable.retain(|key, _| {
            !key.strip_prefix(CODE_WATCH_KEY_PREFIX)
                .is_some_and(|path| Path::new(path).starts_with(repo_root))
        });
        if pending.len() == pending_before && unindexable.len() == unindexable_before {
            return None;
        }
        Some(build_skipped_notes_sidecar(
            sidecar.skipped,
            sidecar.notes_near_size_limit,
            unindexable,
            pending,
            sidecar.frontmatter_unparsed,
            sidecar.skipped_truncated,
            sidecar.near_limit_truncated,
            None,
        ))
    });
}

/// Read `<db>.skipped_notes.json`. Missing or unreadable files are an empty
/// disclosure, not an error — status must not walk the vault as a fallback.
pub fn load_skipped_notes_sidecar(db_path: &Path) -> SkippedNotesSidecar {
    let path = crate::sidecar_path(db_path, SKIPPED_NOTES_SIDECAR_SUFFIX);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return SkippedNotesSidecar::default();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

/// How many owed notes -- and, nw-585, notes indexed without their
/// frontmatter, and nw-p8p1, skipped rows -- `brain status` lists with their
/// reason.
pub const RECONCILIATION_PENDING_STATUS_NOTES: usize = 10;

/// nw-p8p1: whether a `skipped` row of `vault` is the mirror of an owed note
/// (listed under `reconciliation_pending` for the same vault and path), or a
/// stale mirror of one, rather than a note that was skipped.
fn is_owed_mirror_row(sidecar: &SkippedNotesSidecar, vault: &str, row: &SkippedFile) -> bool {
    row.reason.starts_with(WATCH_RECONCILIATION_PENDING_REASON)
        || sidecar
            .reconciliation_pending
            .get(vault)
            .is_some_and(|owed| owed.iter().any(|owed| owed.path == row.path))
}

/// Shape consumed by `brain_status` / `brain_status_json`. Never walks the vault.
pub fn skipped_notes_status_json(db_path: Option<&Path>) -> (serde_json::Value, serde_json::Value) {
    let sidecar = db_path.map(load_skipped_notes_sidecar).unwrap_or_default();
    // nw-p8p1: every write mirrors owed rows into `skipped` (so the cap never
    // cuts them), but they are listed, with their reason, under
    // `reconciliation_pending_notes`. Status lists each owed note once, there,
    // and `count` counts only notes that were skipped.
    let skipped_by_vault: Vec<(&String, &SkippedFile)> = sidecar
        .skipped
        .iter()
        .flat_map(|(vault, rows)| rows.iter().map(move |row| (vault, row)))
        .filter(|(vault, row)| !is_owed_mirror_row(&sidecar, vault, row))
        .collect();
    let skipped_rows: Vec<SkippedFile> = skipped_by_vault
        .iter()
        .map(|(_, row)| (*row).clone())
        .collect();
    let skipped_reasons: Vec<serde_json::Value> = skipped_by_vault
        .iter()
        .take(RECONCILIATION_PENDING_STATUS_NOTES)
        .map(|(vault, row)| {
            serde_json::json!({
                // The v1 flat sidecar named no vault.
                "vault_root": (vault.as_str() != LEGACY_UNATTRIBUTED_VAULT_KEY)
                    .then_some(vault.as_str()),
                "path": row.path,
                "reason_code": row.reason_code,
                "reason": row.reason,
            })
        })
        .collect();
    let near_rows = sidecar.merged_near();
    // nw-653: `paths` carries no reasons, so an owed reconciliation would read
    // like a brainignored note. The uncapped count and the first few owed
    // notes WITH their reason are reported separately.
    let pending_notes: Vec<serde_json::Value> = sidecar
        .reconciliation_pending
        .values()
        .flatten()
        .take(RECONCILIATION_PENDING_STATUS_NOTES)
        .map(|file| serde_json::json!({ "path": file.path, "reason": file.reason }))
        .collect();
    // nw-585: notes indexed without their frontmatter, with the reason, kept
    // apart from `count`/`paths` -- those notes were NOT skipped.
    let frontmatter_notes: Vec<serde_json::Value> = sidecar
        .frontmatter_unparsed
        .iter()
        .take(RECONCILIATION_PENDING_STATUS_NOTES)
        .map(|(path, reason)| serde_json::json!({ "path": path, "reason": reason }))
        .collect();
    let lossy = db_path
        .map(crate::lossy_notes::load_if_present)
        .transpose()
        .map(Option::flatten);
    let (lossy_count, lossy_notes, lossy_error) = match lossy {
        Ok(Some(records)) => {
            let count = records
                .vaults
                .values()
                .map(|paths| paths.len())
                .sum::<usize>();
            let rows: Vec<_> = records
                .vaults
                .iter()
                .flat_map(|(root, paths)| {
                    paths.iter().map(move |(path, generation)| {
                        serde_json::json!({"vault_root": root, "path": path, "reason": "invalid_utf8", "observed_generation": generation})
            })
                })
                .take(RECONCILIATION_PENDING_STATUS_NOTES)
                .collect();
            (Some(count), rows, None)
        }
        Ok(None) => (None, Vec::new(), None),
        Err(error) => (None, Vec::new(), Some(error.to_string())),
    };
    let skipped = serde_json::json!({
        "count": skipped_rows.len(),
        "paths": skipped_rows.iter().map(|file| file.path.clone()).collect::<Vec<_>>(),
        // nw-p8p1: the first rows with their vault and reason (`paths` stays
        // for existing consumers). Same cap as the owed-note list.
        "rows": skipped_reasons,
        "truncated": any_truncation_bit(&sidecar.skipped_truncated),
        "reconciliation_pending": sidecar
            .reconciliation_pending
            .values()
            .map(Vec::len)
            .sum::<usize>(),
        "reconciliation_pending_notes": pending_notes,
        "frontmatter_unparsed": sidecar.frontmatter_unparsed.len(),
        "frontmatter_unparsed_notes": frontmatter_notes,
        "invalid_utf8": lossy_count,
        "invalid_utf8_notes": lossy_notes,
        "invalid_utf8_error": lossy_error,
        "invalid_utf8_scope": "generation_tagged_observations",
    });
    let near = serde_json::json!({
        "count": near_rows.len(),
        "notes": near_rows,
        "truncated": any_truncation_bit(&sidecar.near_limit_truncated),
    });
    (skipped, near)
}

/// Status with graph identity validation. A copied or stale sidecar from a
/// different publication is unknown, even if its numeric generation matches.
pub fn skipped_notes_status_json_for_store(
    store: &GraphStore,
    db_path: Option<&Path>,
) -> (serde_json::Value, serde_json::Value) {
    let (mut skipped, near) = skipped_notes_status_json(db_path);
    if let Some(rows) = skipped["reconciliation_pending_notes"].as_array_mut()
        && rows.iter().any(|row| {
            row["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains(VAULT_INDEX_INTERRUPTED_MARKER))
        })
    {
        let vaults = (!store.is_snapshot_replica())
            .then(|| store.list_vaults(None).ok())
            .flatten();
        for row in rows {
            let Some((root, _)) = row["path"]
                .as_str()
                .zip(row["reason"].as_str())
                .filter(|(_, reason)| reason.contains(VAULT_INDEX_INTERRUPTED_MARKER))
            else {
                continue;
            };
            let recovery = vaults.as_ref().map(|registered| {
                let operation = if registered.iter().any(|vault| vault.root_path == root) {
                    "refresh"
                } else {
                    "add"
                };
                let database = db_path
                    .map(|db| format!(" {}", crate::shell_flag("db", &db.to_string_lossy())))
                    .unwrap_or_default();
                format!(
                    "nestweaver brain {operation} {}{database}",
                    crate::shell_quote(root)
                )
            });
            let message = match recovery.as_deref() {
                Some(command) => format!(
                    "{VAULT_INDEX_INTERRUPTED_MARKER}. Verify daemon status and run {command} if still pending."
                ),
                None => format!(
                    "{VAULT_INDEX_INTERRUPTED_MARKER}. Check the owning instance before retrying."
                ),
            };
            row["reason"] = serde_json::json!(message);
            if let Some(command) = recovery {
                row["recovery_command"] = serde_json::json!(command);
            }
        }
    }
    if let Some(path) = db_path {
        match crate::lossy_notes::load_if_present(path) {
            Ok(Some(records)) if !records.matches_store(store) => {
                skipped["invalid_utf8"] = serde_json::Value::Null;
                skipped["invalid_utf8_notes"] = serde_json::json!([]);
                skipped["invalid_utf8_error"] = serde_json::json!(
                    "decode-quality evidence does not have a verified match to this graph publication"
                );
            }
            Ok(Some(records)) => {
                let generation = store.graph_generation();
                let mut current = Vec::new();
                let mut stale = 0usize;
                for (root, paths) in &records.vaults {
                    for (path, observed_generation) in paths {
                        if *observed_generation == generation {
                            current.push(serde_json::json!({"vault_root": root, "path": path, "reason": "invalid_utf8", "observed_generation": observed_generation}));
                        } else {
                            stale += 1;
                        }
                    }
                }
                skipped["invalid_utf8"] = serde_json::json!(current.len());
                current.truncate(RECONCILIATION_PENDING_STATUS_NOTES);
                skipped["invalid_utf8_notes"] = serde_json::json!(current);
                skipped["invalid_utf8_stale_observations"] = serde_json::json!(stale);
                skipped["invalid_utf8_scope"] =
                    serde_json::json!("current_generation_observations_only");
                skipped["invalid_utf8_count_relation"] = serde_json::json!("gte");
                if store.graph_generation() != generation || store.is_index_publication_dirty() {
                    skipped["invalid_utf8"] = serde_json::Value::Null;
                    skipped["invalid_utf8_notes"] = serde_json::json!([]);
                    skipped["invalid_utf8_error"] = serde_json::json!(
                        "graph publication changed while reading decode-quality evidence"
                    );
                }
            }
            _ => {}
        }
    }
    (skipped, near)
}

/// Index a markdown vault into a persistent `GraphStore` at `db_path`.
///
/// After indexing, if a taxonomy file (`_taxonomy.md`, `taxonomy.md`, or
/// `_brain/taxonomy.md`) is found in the vault, its alias mappings are parsed
/// and saved to `<db_path>.aliases.json` for use by seed resolution at query time.
///
/// `extra_ignore_patterns` are additional glob patterns (on top of
/// `.brainignore` or the built-in defaults) that exclude files from indexing.
pub fn index_markdown_directory(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        crate::index_limits::NoteLimits::default(),
    )
}

/// Like [`index_markdown_directory`] with a caller-supplied note-size policy.
pub fn index_markdown_directory_with_note_limits(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    note_limits: crate::index_limits::NoteLimits,
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        &[],
        note_limits,
    )
}

/// Like [`index_markdown_directory`] but with additional ignore patterns from
/// the `--ignore` CLI flag.
pub fn index_markdown_directory_with_ignore(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
    )
}

/// Like [`index_markdown_directory_with_ignore`] with a caller-supplied
/// note-size policy (`[indexing].max_note_bytes`).
pub fn index_markdown_directory_with_ignore_and_note_limits(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_deletion_count_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        note_limits,
    )
    .map(|result| result.index)
}

/// Like [`index_markdown_directory_with_ignore`] under an exact writer
/// authority already held by a wider CLI operation.
pub fn index_markdown_directory_with_ignore_and_write_lease(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    authority: &nestweaver_store::DbWriteLease,
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_write_lease_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
        authority,
    )
}

/// Like [`index_markdown_directory_with_ignore_and_write_lease`] with a
/// caller-supplied note-size policy.
pub fn index_markdown_directory_with_ignore_and_write_lease_and_note_limits(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
    authority: &nestweaver_store::DbWriteLease,
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_deletion_count_and_write_lease_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        note_limits,
        authority,
    )
    .map(|result| result.index)
}

/// Like [`index_markdown_directory_with_ignore`], but also returns the number
/// of old notes deleted by the successfully committed replacement transaction.
pub fn index_markdown_directory_with_ignore_and_deletion_count(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_deletion_count_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
    )
}

/// Like [`index_markdown_directory_with_ignore_and_deletion_count`] with a
/// caller-supplied note-size policy.
pub fn index_markdown_directory_with_ignore_and_deletion_count_and_note_limits(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    // nw-684 review: acquiring the lease creates the database file, so a
    // refusal over the `.brainignore` must come first.
    validate_vault_ignore(vault_root, extra_ignore_patterns)?;
    let authority = nestweaver_store::acquire_db_write_lease(db_path).map_err(|error| {
        anyhow::anyhow!(
            "cannot index markdown database {}: {error:?}",
            db_path.display()
        )
    })?;
    index_markdown_directory_with_ignore_and_deletion_count_and_write_lease_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        note_limits,
        &authority,
    )
}

/// Full markdown indexing under an exact writer authority already held by a
/// wider CLI operation.
pub fn index_markdown_directory_with_ignore_and_deletion_count_and_write_lease(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    authority: &nestweaver_store::DbWriteLease,
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    index_markdown_directory_with_ignore_and_deletion_count_and_write_lease_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
        authority,
    )
}

/// Full markdown indexing under an exact writer authority with a
/// caller-supplied note-size policy.
pub fn index_markdown_directory_with_ignore_and_deletion_count_and_write_lease_and_note_limits(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
    authority: &nestweaver_store::DbWriteLease,
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    // nw-684 review: refuse over an unloadable `.brainignore` BEFORE the
    // store is opened, so a refused first `brain add` leaves no empty DB.
    validate_vault_ignore(vault_root, extra_ignore_patterns)?;
    let store = GraphStore::open_or_create_with_authority(db_path, authority)
        .with_context(|| format!("failed to open/create GraphStore at {}", db_path.display()))?;
    index_markdown_directory_with_store_and_deletion_count_and_note_limits(
        &store,
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        note_limits,
    )
}

/// Load the vault's ignore set only to prove it loads — the same canonical
/// root the indexer resolves — so an entry point that opens or creates a
/// store can refuse first. The indexer loads it again for real.
fn validate_vault_ignore(
    vault_root: &Path,
    extra_ignore_patterns: &[String],
) -> anyhow::Result<()> {
    let canonical = std::fs::canonicalize(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    crate::brainignore::load_brain_ignore(&canonical, extra_ignore_patterns).map(|_| ())
}

/// Index a markdown vault using an existing GraphStore (for daemon mode).
pub fn index_markdown_directory_with_store(
    store: &GraphStore,
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
) -> Result<MarkdownIndexResult, anyhow::Error> {
    index_markdown_directory_with_store_and_deletion_count(
        store,
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
    )
    .map(|result| result.index)
}

/// Like [`index_markdown_directory_with_store`], but also returns the number
/// of old notes deleted by the successfully committed replacement transaction.
pub fn index_markdown_directory_with_store_and_deletion_count(
    store: &GraphStore,
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    index_markdown_directory_with_store_and_deletion_count_and_note_limits(
        store,
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
    )
}

/// Like [`index_markdown_directory_with_store_and_deletion_count`] with a
/// caller-supplied note-size policy.
pub fn index_markdown_directory_with_store_and_deletion_count_and_note_limits(
    store: &GraphStore,
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    index_markdown_directory_with_store_and_write_gate(
        store,
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        note_limits,
        || Ok(()),
    )
}

/// Full filesystem vault refresh with an engine-owned, yieldable write gate.
#[allow(clippy::too_many_arguments)]
pub fn index_markdown_directory_with_store_and_write_gate<G, F>(
    store: &GraphStore,
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
    acquire_write_guard: F,
) -> Result<MarkdownRefreshResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    index_markdown_directory_with_store_and_write_gate_cancellable(
        store,
        vault_root,
        db_path,
        instance_id,
        vault_name,
        extra_ignore_patterns,
        note_limits,
        None,
        acquire_write_guard,
    )
}

/// [`index_markdown_directory_with_store_and_write_gate`] that observes a
/// cooperative cancellation flag (nw-977), the vault twin of the code path's
/// pre-write cancellation.
///
/// Once `cancel` is set the run stops at the next pre-publication point (a
/// parse throttle wait, a parsed note, the write-headroom reserve, immediately
/// before each attempt to take the write gate, or a wait for another writer's
/// publication after the gate was yielded) and returns [`VaultIndexCancelled`]
/// with the store untouched. The flag is never read once this run holds both
/// the write gate and the publication lease: a publication that started runs
/// to completion or rolls back exactly as without a flag.
#[allow(clippy::too_many_arguments)]
pub fn index_markdown_directory_with_store_and_write_gate_cancellable<G, F>(
    store: &GraphStore,
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
    cancel: Option<&AtomicBool>,
    acquire_write_guard: F,
) -> Result<MarkdownRefreshResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    let canonical = std::fs::canonicalize(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    // nw-436: this reader's prune list is the VAULT one, not the code default
    // `FilesystemReader::with_limits` used to leave in place — see
    // `Self::with_skip_dirs`'s doc comment. Without this, `.claude/skills/*.md`
    // (notes the user wrote) vanished from the graph the same way a code
    // repo's `.claude/` tooling config is meant to.
    let reader = filesystem_note_reader(&canonical, note_limits);
    let ignore_set = crate::brainignore::load_brain_ignore(&canonical, extra_ignore_patterns)?;
    let result = index_into_store_with_write_gate_cancellable(
        &reader,
        store,
        instance_id,
        vault_name,
        &ignore_set,
        None,
        cancel,
        acquire_write_guard,
    )?;

    let aliases = load_taxonomy_aliases(reader.root());
    if !aliases.is_empty() {
        let sidecar_path = crate::sidecar_path(db_path, ".aliases.json");
        match serde_json::to_string(&aliases) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&sidecar_path, json) {
                    tracing::warn!("failed to write aliases sidecar: {e}");
                } else {
                    tracing::info!(
                        path = %sidecar_path.display(),
                        count = aliases.len(),
                        "wrote taxonomy alias sidecar"
                    );
                }
            }
            Err(e) => tracing::warn!("failed to serialize aliases: {e}"),
        }
    }

    Ok(result)
}

/// Load the taxonomy alias map from the sidecar JSON written by
/// `index_markdown_directory`. Returns an empty map when the file is absent
/// or cannot be parsed — callers should treat this as "no aliases known".
///
/// Map shape: `canonical_name → [alias1, alias2, ...]`.
pub fn load_alias_sidecar(db_path: &Path) -> HashMap<String, Vec<String>> {
    crate::migrate_sidecar(db_path, "aliases.json", ".aliases.json");
    let sidecar_path = crate::sidecar_path(db_path, ".aliases.json");
    let Ok(content) = std::fs::read_to_string(&sidecar_path) else {
        return HashMap::new();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

/// Index a markdown vault into an in-memory `GraphStore` (for tests).
pub fn index_markdown_directory_in_memory(
    vault_root: &Path,
    instance_id: &str,
    vault_name: &str,
) -> Result<(MarkdownIndexResult, GraphStore), anyhow::Error> {
    let store = GraphStore::in_memory().context("create in-memory GraphStore")?;
    let canonical = std::fs::canonicalize(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    // nw-436: this reader's prune list is the VAULT one, not the code default
    // `FilesystemReader::with_limits` used to leave in place — see
    // `Self::with_skip_dirs`'s doc comment. Without this, `.claude/skills/*.md`
    // (notes the user wrote) vanished from the graph the same way a code
    // repo's `.claude/` tooling config is meant to.
    let reader = filesystem_note_reader(&canonical, crate::index_limits::NoteLimits::default());
    let ignore_set = crate::brainignore::load_brain_ignore(&canonical, &[])?;
    let result = index_into_store(&reader, &store, instance_id, vault_name, &ignore_set)?;
    Ok((result.index, store))
}

/// Index markdown notes from a caller-provided [`ContentReader`] into `store`.
///
/// Unlike [`index_markdown_directory_with_store`], this does not assume a
/// canonical on-disk vault directory — it indexes whatever the `reader`
/// exposes. This is the entry point used by the server-mode worker when a repo
/// is declared as a markdown vault (`type = "vault"`): the reader is a
/// [`crate::content_reader::GitBareReader`] over a bare clone, which has no
/// working tree, so the `.brainignore` is read from the committed tree through
/// the reader (see [`crate::brainignore::load_brain_ignore_from_reader`]); only
/// an absent one falls back to the built-in defaults.
pub fn index_markdown_with_reader(
    reader: &dyn ContentReader,
    store: &GraphStore,
    instance_id: &str,
    vault_name: &str,
) -> Result<MarkdownIndexResult, anyhow::Error> {
    let ignore_set = crate::brainignore::load_brain_ignore_from_reader(reader, &[])?;
    index_into_store(reader, store, instance_id, vault_name, &ignore_set).map(|result| result.index)
}

/// Server-mode vault entry point: index the markdown exposed by `reader` and
/// record `indexed_sha` on the repo's `Repo` node, while narrowing the caller's
/// write gate to the database-write phase only — the scan and parse passes run
/// off-lock (nw-006).
///
/// `repo_url` doubles as the vault display name and the key from which the
/// `Repo` UID is derived. Recording the SHA (nw-003) lets the worker's
/// up-to-date short-circuit skip an unchanged vault on the next poll; without it
/// the `Repo` row keeps an empty `indexed_sha` and the vault re-indexes every
/// cycle. Mirrors [`crate::index_with_reader_and_write_gate`] for the code path.
pub fn index_markdown_with_reader_and_write_gate<G, F>(
    reader: &dyn ContentReader,
    store: &GraphStore,
    instance_id: &str,
    repo_url: &str,
    indexed_sha: &str,
    acquire_write_guard: F,
) -> Result<MarkdownIndexResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    let ignore_set = crate::brainignore::load_brain_ignore_from_reader(reader, &[])?;
    let result = index_into_store_with_write_gate(
        reader,
        store,
        instance_id,
        repo_url,
        &ignore_set,
        Some(indexed_sha),
        acquire_write_guard,
    )?;

    // Load taxonomy aliases from the reader (server-mode equivalent of the
    // filesystem-based loading in index_markdown_directory_with_store).
    let aliases = load_taxonomy_aliases_from_reader(reader);
    if !aliases.is_empty()
        && let Some(db_path) = store.db_path()
    {
        let sidecar_path = crate::sidecar_path(db_path, ".aliases.json");
        match serde_json::to_string(&aliases) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&sidecar_path, json) {
                    tracing::warn!("failed to write aliases sidecar: {e}");
                } else {
                    tracing::info!(
                        path = %sidecar_path.display(),
                        count = aliases.len(),
                        "wrote taxonomy alias sidecar (server-mode)"
                    );
                }
            }
            Err(e) => tracing::warn!("failed to serialize aliases: {e}"),
        }
    }

    Ok(result.index)
}

/// Upsert the `Repo` node for `repo_url` so its `indexed_sha` equals `sha`,
/// mirroring what the code path does inside its own gated write region
/// (`index.rs`): insert the row when absent, otherwise update the SHA in place.
fn record_repo_indexed_sha(
    store: &GraphStore,
    instance_id: &str,
    repo_url: &str,
    sha: &str,
) -> Result<(), anyhow::Error> {
    let r_uid = repo_uid(instance_id, repo_url);
    if store.lookup_repo(&r_uid).context("lookup_repo")?.is_none() {
        store
            .insert_repo(&Repo {
                uid: r_uid,
                url: repo_url.trim_end_matches('/').to_string(),
                indexed_sha: sha.to_string(),
                staleness_commits_behind: 0,
                instance_id: instance_id.to_string(),
                name: None,
                root_path: None,
            })
            .context("insert_repo")?;
    } else {
        store
            .update_repo_sha(&r_uid, sha)
            .context("update_repo_sha")?;
    }
    Ok(())
}

/// Outcome of an incremental (`--since`) markdown refresh run.
pub struct MarkdownSinceResult {
    pub vault_name: String,
    pub files_checked: usize,
    pub notes_updated: usize,
    pub notes_deleted: usize,
    pub headings_count: usize,
    pub sections_count: usize,
    pub tags_count: usize,
    /// nw-345: one per resolved CANDIDATE, and only for notes this pass
    /// actually CHANGED — a fifth population, and the narrowest of them. It is
    /// not comparable with a full index's `resolved_link_edges`.
    pub changed_note_link_edges: usize,
    /// Notes OBSERVED gone from disk and removed. `notes_deleted` also counts
    /// every rewritten note (a rewrite is a delete plus an insert); nw-651's
    /// full-index handoff needs the removals alone to report `notes_deleted`
    /// with a full index's meaning.
    pub notes_removed: usize,
    /// nw-345's unresolved populations, over the notes this pass rebuilt.
    pub unresolved_link_occurrences: usize,
    pub unresolved_link_section_targets: usize,
    pub unresolved_link_targets: usize,
    pub publication: crate::manifest::GraphMutationPublicationOutcome,
    pub skipped: Vec<SkippedFile>,
    pub notes_near_size_limit: Vec<NearLimitNote>,
    /// nw-585: re-parsed notes indexed without their unparsable frontmatter
    /// (vault-relative). Not in `skipped`: they were indexed.
    pub frontmatter_unparsed: Vec<SkippedFile>,
    /// Vault-relative paths decoded lossily among notes re-read in this run.
    pub invalid_utf8_notes: Vec<String>,
    pub utf8_quality_complete: bool,
    /// nw-kqpx: distinct tags across the notes this pass rebuilt. `tags_count`
    /// sums each note's own distinct tags, which is right for "tags on
    /// changed notes" and wrong for a vault total; the full-refresh hand-off
    /// reports this one.
    pub distinct_tags_count: usize,
    /// nw-bj7i: indexed notes (vault-relative) this pass kept as last indexed
    /// because it could not read them. Each has a disclosed row; the watcher
    /// keeps them owed.
    pub retained_unreadable: Vec<String>,
}

/// Incrementally refresh only the files in `vault_root` whose filesystem
/// modification time is >= `since`. For each matching file the old Note and
/// its descendants are atomically replaced by the re-parsed graph.
/// Files that have not changed are untouched.
///
/// If the vault has never been indexed this function creates it first and
/// behaves like a full index (every file counts as "modified since epoch").
pub fn index_markdown_directory_since(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    index_markdown_directory_since_with_ignore(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        since,
        &[],
    )
}

/// Like [`index_markdown_directory_since`] but with additional ignore patterns.
pub fn index_markdown_directory_since_with_ignore(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    extra_ignore_patterns: &[String],
) -> Result<MarkdownSinceResult, anyhow::Error> {
    // nw-684 review: acquiring the lease creates the database file, so a
    // refusal over the `.brainignore` must come first.
    validate_vault_ignore(vault_root, extra_ignore_patterns)?;
    let authority = nestweaver_store::acquire_db_write_lease(db_path).map_err(|error| {
        anyhow::anyhow!(
            "cannot refresh markdown database {}: {error:?}",
            db_path.display()
        )
    })?;
    index_markdown_directory_since_with_ignore_and_write_lease(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        since,
        extra_ignore_patterns,
        &authority,
    )
}

/// Incremental markdown indexing under an exact writer authority already held
/// by a wider CLI operation.
pub fn index_markdown_directory_since_with_ignore_and_write_lease(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    extra_ignore_patterns: &[String],
    authority: &nestweaver_store::DbWriteLease,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    index_markdown_directory_since_with_ignore_and_write_lease_and_note_limits(
        vault_root,
        db_path,
        instance_id,
        vault_name,
        since,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
        authority,
    )
}

/// Incremental markdown indexing under an exact writer authority with a
/// caller-supplied note-size policy.
#[allow(clippy::too_many_arguments)]
pub fn index_markdown_directory_since_with_ignore_and_write_lease_and_note_limits(
    vault_root: &Path,
    db_path: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
    authority: &nestweaver_store::DbWriteLease,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    // nw-684 review: see the full route.
    validate_vault_ignore(vault_root, extra_ignore_patterns)?;
    let store = GraphStore::open_or_create_with_authority(db_path, authority)
        .with_context(|| format!("failed to open/create GraphStore at {}", db_path.display()))?;
    index_markdown_directory_since_with_store_and_ignore_and_note_limits(
        &store,
        vault_root,
        instance_id,
        vault_name,
        since,
        extra_ignore_patterns,
        note_limits,
    )
}

/// Daemon-owned variant of [`index_markdown_directory_since_with_ignore`].
/// The caller supplies the already-open single writer and is responsible for
/// holding its process-level write gate for the duration of the refresh.
pub fn index_markdown_directory_since_with_store_and_ignore(
    store: &GraphStore,
    vault_root: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    extra_ignore_patterns: &[String],
) -> Result<MarkdownSinceResult, anyhow::Error> {
    index_markdown_directory_since_with_store_and_ignore_and_note_limits(
        store,
        vault_root,
        instance_id,
        vault_name,
        since,
        extra_ignore_patterns,
        crate::index_limits::NoteLimits::default(),
    )
}

/// Daemon-owned incremental refresh with a caller-supplied note-size policy.
pub fn index_markdown_directory_since_with_store_and_ignore_and_note_limits(
    store: &GraphStore,
    vault_root: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    let canonical = std::fs::canonicalize(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    // nw-436: this reader's prune list is the VAULT one, not the code default
    // `FilesystemReader::with_limits` used to leave in place — see
    // `Self::with_skip_dirs`'s doc comment. Without this, `.claude/skills/*.md`
    // (notes the user wrote) vanished from the graph the same way a code
    // repo's `.claude/` tooling config is meant to.
    let reader = filesystem_note_reader(&canonical, note_limits);
    let ignore_set = crate::brainignore::load_brain_ignore(&canonical, extra_ignore_patterns)?;
    index_markdown_since_with_reader(store, &reader, instance_id, vault_name, since, &ignore_set)
}

/// Incremental daemon refresh whose caller lets the engine yield its gate.
/// Acquire both authorities before collecting the graph-dependent refresh plan.
#[allow(clippy::too_many_arguments)]
pub fn index_markdown_directory_since_with_store_and_write_gate<G>(
    store: &GraphStore,
    vault_root: &Path,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    extra_ignore_patterns: &[String],
    note_limits: crate::index_limits::NoteLimits,
    mut acquire_write_guard: impl FnMut() -> Result<G, anyhow::Error>,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    let canonical = std::fs::canonicalize(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    let reader = filesystem_note_reader(&canonical, note_limits);
    let ignore_set = crate::brainignore::load_brain_ignore(&canonical, extra_ignore_patterns)?;
    let (_guard, publication) = loop {
        let guard = acquire_write_guard()?;
        if let Some(publication) = store.try_acquire_index_publication_lease()? {
            break (guard, publication);
        }
        drop(guard);
        store.wait_until_index_publication_unowned();
    };
    index_markdown_since_with_reader_mode(
        store,
        &reader,
        instance_id,
        vault_name,
        since,
        &ignore_set,
        None,
        Some(publication),
    )
}

type WatchLeaseAcquirer<'a> =
    dyn Fn() -> Result<Option<Box<dyn crate::watcher::WatchMutationLease>>, anyhow::Error> + 'a;

/// Incremental watcher inventory: retain indexed identities unless an explicit
/// event proves removal. This avoids a recursive vault scan for each batch.
struct WatchedNoteReader {
    filesystem: crate::content_reader::FilesystemReader,
    files: Vec<PathBuf>,
    changed: HashSet<PathBuf>,
    /// Symlink events: not followed, disclosed through the same prune
    /// channel the full walk uses.
    symlinks: Vec<crate::content_reader::SkippedDir>,
    /// nw-1145: rows for directories the watcher cannot subscribe to, written
    /// back by the batch's own merge (see `ContentReader::watcher_disclosures`).
    unwatchable: Vec<SkippedFile>,
    /// nw-668: the text of every CHANGED note exactly as this refresh read,
    /// parsed and committed it, keyed by vault-relative path. The watcher's
    /// cross-domain scan runs over this rather than re-reading the file: a
    /// later save would otherwise be scanned against the section line spans
    /// of the earlier one.
    captured: std::sync::Mutex<HashMap<PathBuf, String>>,
}

impl ContentReader for WatchedNoteReader {
    fn root(&self) -> &Path {
        self.filesystem.root()
    }
    fn version_id(&self) -> &str {
        "watched-events"
    }
    fn list_files(&self) -> Result<Vec<PathBuf>, anyhow::Error> {
        Ok(self.files.clone())
    }
    fn read_file(&self, path: &Path) -> Result<String, anyhow::Error> {
        self.read_file_with_utf8_quality(path)
            .map(|(source, _)| source)
    }
    fn read_file_with_utf8_quality(
        &self,
        path: &Path,
    ) -> Result<(String, Option<bool>), anyhow::Error> {
        let (source, quality) = self.filesystem.read_file_with_utf8_quality(path)?;
        if self.changed.contains(path) {
            self.captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(path.to_path_buf(), source.clone());
        }
        Ok((source, quality))
    }
    fn file_meta_nanos(&self, path: &Path) -> Result<Option<(u64, u64)>, anyhow::Error> {
        if self.changed.contains(path) {
            let size = std::fs::metadata(self.root().join(path))?.len();
            Ok(Some((u64::MAX, size)))
        } else {
            Ok(Some((0, 0)))
        }
    }
    fn max_source_file_bytes(&self) -> u64 {
        self.filesystem.max_source_file_bytes()
    }
    fn skipped_dirs(&self) -> Vec<crate::content_reader::SkippedDir> {
        self.symlinks.clone()
    }
    fn watcher_disclosures(&self) -> Vec<SkippedFile> {
        self.unwatchable.clone()
    }
}

/// Whether a vault-relative path is present under `root` with this exact
/// casing. A case-insensitive volume still reports the other case as existing
/// to `metadata`, which left a renamed directory's old notes in the graph.
///
/// `Unreadable` is not absence: a directory the process cannot list was not
/// observed gone, and callers must not delete the notes under it.
///
/// nw-0rmg: `RootMissing` is not absence either. When the vault root itself is
/// gone (moved, renamed, unmounted) or is no longer a directory, every note
/// would read `Absent`, and a watched batch would delete the whole vault.
/// Callers refuse the batch instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExactPathState {
    Present,
    Absent,
    Unreadable,
    RootMissing,
}

#[derive(Clone, Debug)]
enum DirectoryListing {
    Names(HashSet<std::ffi::OsString>),
    Missing,
    Unreadable,
}

pub(crate) struct ExactPathCache {
    dirs: HashMap<PathBuf, DirectoryListing>,
}

/// nw-0rmg: whether the vault root is still a directory right now. The
/// cache lists each directory once, so a root that moves after its listing
/// was cached would otherwise make every later path read `Absent`. Absence
/// is only trusted while the root is still there.
fn vault_root_is_dir(root: &Path) -> bool {
    std::fs::metadata(root).is_ok_and(|meta| meta.is_dir())
}

// Capture the directory object before planning. A replacement at the same
// path can be an entirely different vault even when it is a directory.
#[cfg(unix)]
fn watched_root_identity(root: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(root).ok()?;
    meta.is_dir().then_some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn watched_root_identity(root: &Path) -> Option<(PathBuf, std::time::SystemTime)> {
    let meta = std::fs::metadata(root).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some((root.canonicalize().ok()?, meta.created().ok()?))
}

impl ExactPathCache {
    pub(crate) fn new() -> Self {
        Self {
            dirs: HashMap::new(),
        }
    }

    pub(crate) fn state(&mut self, root: &Path, rel: &Path) -> ExactPathState {
        let mut dir = root.to_path_buf();
        let mut saw_component = false;
        for component in rel.components() {
            let name = match component {
                std::path::Component::CurDir => continue,
                std::path::Component::Normal(name) => name,
                _ => return ExactPathState::Absent,
            };
            let at_root = !saw_component;
            saw_component = true;
            let listing =
                self.dirs
                    .entry(dir.clone())
                    .or_insert_with(|| match std::fs::read_dir(&dir) {
                        Ok(entries) => DirectoryListing::Names(
                            entries
                                .filter_map(|entry| entry.ok())
                                .map(|entry| entry.file_name())
                                .collect(),
                        ),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            DirectoryListing::Missing
                        }
                        // nw-0rmg: a vault root replaced by a plain file is as
                        // gone as a missing one. Below the root, a component
                        // that is a file keeps its old (unreadable) meaning.
                        Err(error)
                            if dir.as_path() == root
                                && error.kind() == std::io::ErrorKind::NotADirectory =>
                        {
                            DirectoryListing::Missing
                        }
                        Err(_) => DirectoryListing::Unreadable,
                    });
            match listing {
                DirectoryListing::Unreadable => return ExactPathState::Unreadable,
                DirectoryListing::Missing if at_root => return ExactPathState::RootMissing,
                // nw-0rmg: re-stat the root before inferring absence. A root
                // moved after its listing was cached reads `Absent` for an
                // uncached directory (and for a name the cached listing
                // lacks), which would delete notes the batch never saw gone.
                DirectoryListing::Missing => {
                    return if vault_root_is_dir(root) {
                        ExactPathState::Absent
                    } else {
                        ExactPathState::RootMissing
                    };
                }
                DirectoryListing::Names(names) if !names.contains(name) => {
                    return if vault_root_is_dir(root) {
                        ExactPathState::Absent
                    } else {
                        ExactPathState::RootMissing
                    };
                }
                DirectoryListing::Names(_) => {}
            }
            dir.push(name);
        }
        if saw_component || root.is_dir() {
            ExactPathState::Present
        } else {
            ExactPathState::RootMissing
        }
    }
}

/// `read_file` stringifies the IO error, so the `NotFound` kind does not
/// survive the `anyhow` conversion. The platform text is what the watcher sees.
fn note_source_is_missing(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("No such file")
        || text.contains("os error 2")
        || text.contains("The system cannot find the file")
}

/// Commit the watcher's changed `paths` through the incremental indexer.
/// Returns the source text of each changed note that was read (keyed by
/// vault-relative path) — the exact text parsed and committed — so the
/// watcher's sidecars mirror the committed representation (nw-668). A note
/// that was not read (oversized, deleted) has no entry.
///
/// nw-666: a path that cannot be stat-ed for any reason other than absence
/// (typically a directory that lost search permission) no longer fails the
/// batch. The indexed note is retained, its directory is disclosed through the
/// reader's prune channel, and the path comes back in
/// [`WatchedRefresh::not_landed`] so the caller keeps it owed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_watched_paths(
    store: &GraphStore,
    vault_root: &Path,
    instance_id: &str,
    vault_name: &str,
    paths: &[PathBuf],
    ignore_set: &GlobSet,
    note_limits: crate::index_limits::NoteLimits,
    unwatchable: &[SkippedFile],
    admitted_root_matches: &dyn Fn() -> bool,
    lease: &WatchLeaseAcquirer<'_>,
) -> Result<WatchedRefresh, anyhow::Error> {
    let root_identity = watched_root_identity(vault_root);
    if !admitted_root_matches() {
        return Err(crate::watcher::VaultRootGone {
            root: vault_root.to_path_buf(),
        }
        .into());
    }
    let v_uid = vault_uid(instance_id, &vault_root.to_string_lossy());
    let mut not_landed = Vec::new();
    let mut files: HashSet<PathBuf> = store
        .list_notes(Some(&v_uid))?
        .into_iter()
        .map(|n| PathBuf::from(n.file_path))
        .collect();
    let mut changed = HashSet::new();
    let mut symlinks = Vec::new();
    let mut not_symlinks = Vec::new();
    let mut exact_paths = ExactPathCache::new();
    // nw-bj7i: a directory at a `.md` path adds its notes to this queue, so
    // it is walked as a list, not iterated as the caller's slice.
    let mut queue: Vec<PathBuf> = paths.to_vec();
    let mut queued: HashSet<PathBuf> = queue.iter().cloned().collect();
    let mut next = 0;
    while next < queue.len() {
        // nw-0rmg test hook: runs once each earlier queue item is finished,
        // with how many items have been visited.
        #[cfg(test)]
        if next > 0 {
            AFTER_WATCHED_PATH.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(next);
                }
            });
        }
        let path = queue[next].clone();
        next += 1;
        let path = &path;
        let relative = path
            .strip_prefix(vault_root)
            .context("watched path outside vault")?
            .to_path_buf();
        // Inspect links first: a dangling link (or a missing descendant of
        // a linked directory) is not an ordinary absent note.
        if let Some(link) = watched_symlink(vault_root, path) {
            files.remove(&relative);
            let link_relative = link.strip_prefix(vault_root)?;
            symlinks.push(crate::content_reader::symlink_row(&link, link_relative));
            continue;
        }
        // Case-insensitive volumes report the other spelling as present.
        // A rename is a deletion of the stored spelling, not an update of it.
        match exact_paths.state(vault_root, &relative) {
            ExactPathState::Absent => {
                files.remove(&relative);
                // The path is gone, so a symlink skip row recorded for it is too.
                not_symlinks.push(relative.to_string_lossy().into_owned());
                continue;
            }
            // nw-0rmg: a missing vault root is not evidence that any note
            // was deleted. Refuse before anything is planned or written.
            ExactPathState::RootMissing => {
                return Err(crate::watcher::VaultRootGone {
                    root: vault_root.to_path_buf(),
                }
                .into());
            }
            ExactPathState::Present | ExactPathState::Unreadable => {}
        }
        not_symlinks.push(relative.to_string_lossy().into_owned());
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                let canonical = std::fs::canonicalize(path)?;
                if !canonical.starts_with(vault_root) {
                    tracing::warn!(path = %path.display(), "skipping watched note outside vault");
                    files.remove(&relative);
                    continue;
                }
                files.insert(relative.clone());
                changed.insert(relative);
            }
            // nw-bj7i: not a file. A directory named `*.md` (or a note
            // replaced by one) is not a note, as a full walk would not index
            // it, so any stored note of that name goes, and the notes inside
            // it join this batch. Anything else (a socket, a FIFO, or a path
            // that changed type since the event) is not a note either. None of
            // these fails the batch.
            Ok(metadata) => {
                files.remove(&relative);
                if metadata.is_dir() {
                    let mut inside = Vec::new();
                    crate::watcher::collect_markdown_files(
                        path,
                        vault_root,
                        ignore_set,
                        &mut inside,
                    );
                    for note in inside {
                        if queued.insert(note.clone()) {
                            queue.push(note);
                        }
                    }
                }
            }
            Err(error) if stat_error_means_absent(&error) => {
                // nw-0rmg: a root that moved since the exact-path check makes
                // this note read absent too. Refuse instead of deleting it.
                if !vault_root_is_dir(vault_root) {
                    return Err(crate::watcher::VaultRootGone {
                        root: vault_root.to_path_buf(),
                    }
                    .into());
                }
                files.remove(&relative);
            }
            Err(error) => {
                // nw-666: do not mark it changed, and drop it from the reader's
                // listing. The disclosed row then makes the since route treat
                // it as "not observed" (kept, never deleted, never re-read as
                // an affected source), exactly like a note the full walk could
                // not reach. The path is reported as not landed so it stays
                // owed. One unreadable note must not fail the readable notes
                // in the batch.
                files.remove(&relative);
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "watched note could not be stat-ed; retaining it and keeping it owed"
                );
                // A permission failure names the first directory on the way
                // down that refuses search, so its remedy (`chmod`) can work.
                // Any other kind names the note itself with the error kind;
                // never "." (that would cover the whole vault) and never a
                // readable parent.
                // The row has its own reason so its text can say the rest of
                // the batch landed and name a note as a note.
                let (row_path, reason, detail) =
                    if error.kind() == std::io::ErrorKind::PermissionDenied {
                        let (dir, note) = first_unsearchable_ancestor(vault_root, &relative);
                        let detail = match note {
                            Some(note) => format!("{error}; {note}"),
                            None => error.to_string(),
                        };
                        (
                            dir,
                            crate::content_reader::UNSEARCHABLE_WATCHED_DIR_REASON,
                            detail,
                        )
                    } else {
                        (
                            relative.to_string_lossy().into_owned(),
                            crate::content_reader::UNREADABLE_WATCHED_NOTE_REASON,
                            format!("{:?}: {error}", error.kind()),
                        )
                    };
                symlinks.push(crate::content_reader::SkippedDir {
                    path: row_path,
                    reason: reason.to_string(),
                    matched_pattern: None,
                    detail: Some(detail),
                });
                not_landed.push(path.clone());
            }
        }
    }
    let reader = WatchedNoteReader {
        filesystem: filesystem_note_reader(vault_root, note_limits),
        files: files.into_iter().collect(),
        changed,
        symlinks,
        unwatchable: unwatchable.to_vec(),
        captured: std::sync::Mutex::new(HashMap::new()),
    };
    // The write lease may wait behind another publisher. Revalidate after
    // acquiring it, immediately before each planned transaction. Once a
    // transaction may have been attempted, use an ordinary error so the
    // caller cannot release a possibly changed publication as unchanged.
    let attempted = std::cell::Cell::new(false);
    let checked_lease = || {
        let guard = lease();
        if matches!(&guard, Err(error)
            if error.downcast_ref::<crate::watcher::WatchMutationRefused>().is_some())
        {
            return guard;
        }
        // The caller's lease factory also checks ignore policy. A root loss
        // can make that check fail before it returns the guard; retain the
        // root-loss reason even then, except when shutdown already won.
        if root_identity.is_none()
            || watched_root_identity(vault_root) != root_identity
            || !admitted_root_matches()
        {
            if attempted.get() {
                return Err(crate::watcher::VaultRootLostDuringPublication {
                    root: vault_root.to_path_buf(),
                }
                .into());
            }
            return Err(crate::watcher::VaultRootGone {
                root: vault_root.to_path_buf(),
            }
            .into());
        }
        let guard = guard?;
        attempted.set(true);
        Ok(guard)
    };
    let since = index_markdown_since_with_reader_mode(
        store,
        &reader,
        instance_id,
        vault_name,
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1),
        ignore_set,
        Some(&checked_lease),
        None,
    )?;
    // nw-bj7i: indexed notes the refresh kept because it could not read them
    // stay owed, exactly like a note that could not be stat-ed above.
    for retained in &since.retained_unreadable {
        let retained = vault_root.join(retained);
        if !not_landed.contains(&retained) {
            not_landed.push(retained);
        }
    }
    forget_symlink_rows(store.db_path(), vault_root, &not_symlinks);
    Ok(WatchedRefresh {
        captured: reader
            .captured
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        not_landed,
    })
}

/// Whether a failed `stat` of a watched note proves the path cannot exist
/// (deletion inferred, nothing owed). Permission failures and transient kinds
/// prove nothing, so those keep the note and owe it.
fn stat_error_means_absent(error: &std::io::Error) -> bool {
    // `ErrorKind::FilesystemLoop` is not stable on the pinned toolchain, so a
    // symlink loop is recognised by its raw errno.
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    ) || error.raw_os_error() == Some(libc::ELOOP)
}

/// The outermost directory on the way to `relative` that refuses a lookup of
/// the next component (the one to `chmod`), vault-relative, `.` for the vault
/// root. Falls back to the immediate parent when every step answers.
fn first_unsearchable_ancestor(
    vault_root: &Path,
    relative: &Path,
) -> (String, Option<&'static str>) {
    // A vault root (or a directory above it) that refuses search cannot be
    // fixed with a chmod of ".", so say where the refusal is.
    if matches!(
        std::fs::metadata(vault_root),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied
    ) {
        return (
            ".".to_string(),
            Some("the vault root, or a directory above it, refuses search"),
        );
    }
    let mut dir = vault_root.to_path_buf();
    let mut dir_relative = PathBuf::new();
    for component in relative.components() {
        let next = dir.join(component);
        if matches!(
            std::fs::metadata(&next),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied
        ) {
            return (
                if dir_relative.as_os_str().is_empty() {
                    ".".to_string()
                } else {
                    dir_relative.to_string_lossy().into_owned()
                },
                None,
            );
        }
        dir = next;
        dir_relative.push(component);
    }
    (
        relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| ".".to_string(), |p| p.to_string_lossy().into_owned()),
        None,
    )
}

/// nw-bj7i: disclose an indexed note a refresh kept because it could not read
/// it. When a directory on the way refuses search, the row names that
/// directory (one `chmod` fixes every note beneath it), as
/// [`refresh_watched_paths`] does for a failed stat; otherwise it names the
/// note. A coverage-gap row, so the vault's derivation is not stamped current
/// while it stands. Returns whether a row was added (one per path).
fn push_unread_indexed_note_row(
    skipped: &mut Vec<SkippedFile>,
    vault_root: &Path,
    relative: &Path,
    error: &anyhow::Error,
) -> bool {
    let permission = matches!(
        std::fs::metadata(vault_root.join(relative)),
        Err(stat) if stat.kind() == std::io::ErrorKind::PermissionDenied
    );
    let pruned = if permission {
        let (dir, note) = first_unsearchable_ancestor(vault_root, relative);
        crate::content_reader::SkippedDir {
            path: dir,
            reason: crate::content_reader::UNSEARCHABLE_WATCHED_DIR_REASON.to_string(),
            matched_pattern: None,
            detail: Some(match note {
                Some(note) => format!("{error:#}; {note}"),
                None => format!("{error:#}"),
            }),
        }
    } else {
        crate::content_reader::SkippedDir {
            path: relative.to_string_lossy().into_owned(),
            reason: crate::content_reader::UNREADABLE_WATCHED_NOTE_REASON.to_string(),
            matched_pattern: None,
            detail: Some(format!("{error:#}")),
        }
    };
    let Some(row) = crate::index::disclose_pruned_dir(pruned, crate::index::SkipDirCaller::Vault)
    else {
        return false;
    };
    if skipped.iter().any(|existing| existing.path == row.path) {
        return false;
    }
    skipped.push(row);
    true
}

/// What [`refresh_watched_paths`] produced.
pub(crate) struct WatchedRefresh {
    /// The text of each changed note as committed, keyed by vault-relative path.
    pub(crate) captured: HashMap<PathBuf, String>,
    /// Watched paths retained without being refreshed because they could not
    /// be stat-ed (nw-666) or read (nw-bj7i). The caller owes them a replay.
    pub(crate) not_landed: Vec<PathBuf>,
}

/// Drain a vault reader's prune recorder into skip rows, for every vault route
/// (the full index and the `--since` refresh) — ONE drain, so the two cannot
/// disagree about the same vault (nw-436/nw-651).
///
/// CALL ONLY IMMEDIATELY AFTER `list_files`: the recorder is cleared at the top
/// of every walk.
///
/// nw-651: `.brainignore` is applied per NOTE after the walk, not by the
/// walker, so a brainignored directory is still descended and — when it is
/// unreadable — still records an `UNREADABLE_DIR_REASON` row. Nothing beneath
/// it would have been indexed, so that row is dropped here: ignore rules win,
/// exactly as `.gitignore` wins by never letting the walker descend.
fn disclose_vault_prunes(reader: &dyn ContentReader, ignore_set: &GlobSet) -> Vec<SkippedFile> {
    reader
        .skipped_dirs()
        .into_iter()
        .filter(|pruned| match pruned.reason.as_str() {
            crate::content_reader::UNREADABLE_DIR_REASON
            | crate::content_reader::UNSEARCHABLE_WATCHED_DIR_REASON => {
                !brainignore_covers_dir(&pruned.path, ignore_set)
            }
            crate::content_reader::UNREADABLE_WATCHED_NOTE_REASON => {
                !crate::brainignore::is_ignored(&pruned.path, ignore_set)
            }
            // A symlink `.brainignore` excludes would not have been indexed
            // had it been a real file or directory, so it is not a skip.
            crate::content_reader::SYMLINK_REASON => {
                !crate::brainignore::is_ignored(&pruned.path, ignore_set)
                    && !brainignore_covers_dir(&pruned.path, ignore_set)
            }
            _ => true,
        })
        .filter_map(|pruned| {
            crate::index::disclose_pruned_dir(pruned, crate::index::SkipDirCaller::Vault)
        })
        .collect()
}

/// Whether `.brainignore` excludes every note a directory could hold, judged
/// by the directory itself or a note nested two levels inside it (globset's
/// `*` crosses `/`, so `dir/**`, `dir/*` and `**/dir/**` all match the probe).
/// A pattern that excludes only SOME of its notes does not cover it: the row
/// stays, erring toward disclosure. The probe is a `.md` path on purpose: a
/// vault indexes only Markdown, so a pattern like `locked/*.md` covers
/// everything the directory could contribute.
fn brainignore_covers_dir(dir: &str, ignore_set: &GlobSet) -> bool {
    dir != "."
        && (crate::brainignore::is_ignored(dir, ignore_set)
            || crate::brainignore::is_ignored(
                &format!("{dir}/nestweaver-probe/nestweaver-probe.md"),
                ignore_set,
            ))
}

/// Directories the last walk of `reader` could not read (vault-relative), for
/// the refresh's deletion guard. `.` stands for "somewhere unknown" and covers
/// everything. Same recorder, same "call right after `list_files`" rule as
/// [`disclose_vault_prunes`].
fn unreadable_dirs(reader: &dyn ContentReader) -> Vec<PathBuf> {
    reader
        .skipped_dirs()
        .into_iter()
        .filter(|row| crate::content_reader::is_unreadable_reason(&row.reason))
        .map(|row| PathBuf::from(row.path))
        .collect()
}

fn index_markdown_since_with_reader(
    store: &GraphStore,
    reader: &dyn ContentReader,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    ignore_set: &GlobSet,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    index_markdown_since_with_reader_mode(
        store,
        reader,
        instance_id,
        vault_name,
        since,
        ignore_set,
        None,
        None,
    )
}

/// Refuse a vault name the store would reject, BEFORE the publication marker.
///
/// The store refuses a control character in a vault name, but it does so
/// inside the bulk write, which runs after `begin_graph_mutation_publication`
/// has made the durable dirty marker. A dropped guard deliberately leaves that
/// marker, so a rejected `brain add` of a folder named with a control
/// character wedged every later vault write ("refusing to overwrite a dirty
/// publication") until a daemon restart. Checking here keeps the refusal a
/// plain error with nothing published. The name is usually the folder's own
/// name, so the message says how to give another one.
fn refuse_unstorable_vault_name(vault_name: &str, vault_root: &Path) -> anyhow::Result<()> {
    if let Some(problem) = nestweaver_schema::source_name_problem(vault_name) {
        anyhow::bail!(
            "invalid vault name {vault_name:?} for {}: {problem}; pass a valid --name \
             (MCP: `name`) to register this folder under another name",
            vault_root.display()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn index_markdown_since_with_reader_mode(
    store: &GraphStore,
    reader: &dyn ContentReader,
    instance_id: &str,
    vault_name: &str,
    since: std::time::SystemTime,
    ignore_set: &GlobSet,
    watch_lease: Option<&WatchLeaseAcquirer<'_>>,
    publication_lease: Option<nestweaver_store::IndexPublicationLease<'_>>,
) -> Result<MarkdownSinceResult, anyhow::Error> {
    let vault_root = reader.root();
    let root_str = vault_root.to_string_lossy().into_owned();
    let v_uid = vault_uid(instance_id, &root_str);
    let vault_name =
        &crate::vault_registration::effective_vault_name(store, &v_uid, vault_name, vault_root);
    refuse_unstorable_vault_name(vault_name, vault_root)?;
    crate::vault_registration::refuse_new_local_vault(
        store,
        &v_uid,
        vault_name,
        vault_root,
        instance_id,
    )?;

    let existing_notes = store
        .list_notes(Some(&v_uid))
        .context("list existing vault notes")?;
    let vault_existed = store.lookup_vault(&v_uid).is_ok();
    let existing_note_uids = existing_notes
        .iter()
        .map(|note| note.uid.clone())
        .collect::<std::collections::HashSet<_>>();

    // NANOSECONDS, to match `ContentReader::file_meta_nanos` (nw-200) — but FLOORED
    // TO THE SECOND first.
    //
    // Both sides must share a unit, and naively converting `since` to exact
    // nanoseconds is not enough: a filesystem whose mtime granularity is
    // coarser than the caller's clock stamps a write performed AFTER `since`
    // with a value slightly BEFORE it. On Linux the VFS stamps mtime from a
    // clock "updated every jiffy" (Documentation/filesystems/multigrain-ts.rst),
    // so a note written microseconds after `since` can carry an mtime up to a
    // jiffy earlier and be silently skipped — the exact miss this filter exists
    // to prevent.
    //
    // Flooring restores the previous behaviour, where BOTH sides were truncated
    // to whole seconds and anything written within `since`'s second compared
    // greater-or-equal. The error is deliberately one-sided: flooring can only
    // ever include a few extra notes, which costs a re-parse, and can never
    // exclude one that was genuinely written after the threshold.
    //
    // The file CACHE keeps full nanosecond precision — that is what closes the
    // same-second edit bug. This coarsening applies only to the `--since`
    // threshold, where inclusiveness beats sharpness.
    let since_nanos = since
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_mul(1_000_000_000);

    let all_files = reader.list_files()?;
    let note_limit_bytes = reader.max_source_file_bytes();

    let mut files_checked = 0usize;
    let mut candidates = Vec::new();
    let mut indexed_paths: HashMap<String, (String, PathBuf)> = HashMap::new();
    let mut eligible_note_uids = HashSet::new();
    // Eligible notes over the size limit: observed (so they never trip the
    // empty-scan guard below) but not kept.
    let mut oversized_note_uids = HashSet::new();
    // nw-651: the same drain the full index runs, so an unreadable (or
    // pruned) directory is disclosed on this route too.
    // The watcher's own rows go first: the stable sort and the per-path dedup
    // later keep the first row for a path, and the watcher's row for a
    // directory it could not watch carries the more specific remedy (nw-666).
    let prunes = disclose_vault_prunes(reader, ignore_set);
    let mut skipped: Vec<SkippedFile> = reader.watcher_disclosures();
    skipped.extend(prunes);
    let unreadable = unreadable_dirs(reader);
    let mut notes_near_size_limit: Vec<NearLimitNote> = Vec::new();
    let mut touched_paths: Vec<String> = Vec::new();
    // nw-bj7i: indexed notes this pass could not read, kept as last indexed
    // like a note under an unreadable directory (`unread_note_uids` below).
    let mut kept_unreadable_uids: HashSet<String> = HashSet::new();
    let mut retained_unreadable: Vec<String> = Vec::new();

    for rel_path in all_files {
        if !is_eligible_vault_note(&rel_path, reader, ignore_set) {
            continue;
        }

        files_checked += 1;
        let rel_path_str = rel_path.to_string_lossy().into_owned();
        let n_uid = note_uid(&v_uid, &rel_path_str);
        eligible_note_uids.insert(n_uid.clone());
        // nw-653: a note the graph has never held is changed by definition,
        // whatever its mtime. `since` answers "what changed after the graph
        // last saw this file"; for a file it never saw (its create event was
        // lost while no watcher was processing) an mtime cutoff skipped it on
        // every later refresh, forever.
        let never_indexed = !existing_note_uids.contains(&n_uid);

        // Parse changed files now. Unchanged sources are read later only when
        // the affected-source closure shows their outgoing links may change.
        let changed = match reader.file_meta_nanos(&rel_path) {
            Ok(Some((mtime_nanos, file_size))) => {
                let changed = mtime_nanos >= since_nanos || never_indexed;
                if changed {
                    touched_paths.push(rel_path_str.clone());
                    if let Some(near) = maybe_near_limit(&rel_path_str, file_size, note_limit_bytes)
                    {
                        notes_near_size_limit.push(near);
                    }
                }
                if file_size > note_limit_bytes {
                    // Skip and disclose, and do not fail the watcher batch. An already-indexed note is DROPPED, as a full
                    // refresh drops it: its stored text is not what the file
                    // says any more, so keeping it left stale text searchable
                    // and, with the file's mtime changed, replayed the note
                    // on every watcher start.
                    oversized_note_uids.insert(n_uid.clone());
                    skipped.push(oversized_skip(
                        rel_path_str.clone(),
                        file_size,
                        note_limit_bytes,
                    ));
                    tracing::warn!("skipping oversized file: {}", rel_path_str);
                    continue;
                }
                changed
            }
            Ok(None) => true, // bare repo: no mtime, process unconditionally
            Err(error) => {
                if existing_note_uids.contains(&n_uid) {
                    // nw-bj7i: only the watch route has a channel that keeps
                    // the note owed; the other routes keep their refusal.
                    if watch_lease.is_some() {
                        push_unread_indexed_note_row(&mut skipped, vault_root, &rel_path, &error);
                        kept_unreadable_uids.insert(n_uid);
                        retained_unreadable.push(rel_path_str);
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "cannot safely read metadata for indexed note {rel_path_str}: {error}"
                    ));
                }
                continue;
            }
        };
        if !changed {
            if existing_note_uids.contains(&n_uid) {
                indexed_paths.insert(n_uid, (rel_path_str, vault_root.join(&rel_path)));
            }
            continue;
        }
        let (source, utf8_lossy) = match reader.read_file_with_utf8_quality(&rel_path) {
            Ok(s) => s,
            Err(err) => {
                if existing_note_uids.contains(&n_uid) {
                    // nw-bj7i: on the watch route an unreadable indexed note
                    // keeps its stored body, is disclosed and stays owed; the
                    // rest of the batch lands. A parse error below keeps its
                    // refusal: it is not a read failure.
                    if watch_lease.is_some() {
                        push_unread_indexed_note_row(&mut skipped, vault_root, &rel_path, &err);
                        kept_unreadable_uids.insert(n_uid);
                        retained_unreadable.push(rel_path_str);
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "cannot safely rebuild wikilinks for indexed note {rel_path_str}: {err}"
                    ));
                }
                tracing::warn!("read error {}: {err}", rel_path_str);
                // nw-653: disclose like the full index does, so the failure
                // is visible and remembered rather than retried blind.
                skipped.push(note_read_failure_skip(rel_path_str, &err, note_limit_bytes));
                continue;
            }
        };

        let parsed: ParsedNote = match parse_markdown(&rel_path_str, &source) {
            Ok(p) => p,
            Err(err) => {
                if existing_note_uids.contains(&n_uid) {
                    return Err(anyhow::anyhow!(
                        "cannot safely rebuild wikilinks for indexed note {rel_path_str}: {err}"
                    ));
                }
                tracing::warn!("parse error {rel_path_str}: {err}");
                skipped.push(SkippedFile::new(
                    rel_path_str,
                    SkipReasonCode::ParseError,
                    err.to_string(),
                ));
                continue;
            }
        };
        candidates.push(ParsedCandidate {
            rel_path: rel_path_str,
            abs_path: vault_root.join(&rel_path),
            note_uid: n_uid,
            parsed,
            changed,
            utf8_lossy,
        });
    }

    // nw-287: the incremental path deletes just as totally as the full one.
    // With an empty scan every indexed note falls into `removed_uids` below, so
    // an unreadable or unmounted vault empties the graph here too. Same guard,
    // same reason: a deletion must be observed, never inferred from silence.
    if watch_lease.is_none()
        && eligible_note_uids.is_empty()
        && vault_existed
        && !existing_notes.is_empty()
    {
        anyhow::bail!(
            "refusing to refresh vault '{vault_name}': the scan found no note files, but {} \
             note(s) are indexed. Committing this would delete every one of them. Check that \
             the vault directory is readable and mounted; if it really is empty, drop it with \
             `nestweaver brain remove`.",
            existing_notes.len()
        );
    }

    // nw-651: a note under a directory this walk could not read was not
    // OBSERVED gone, so it is kept (nw-287: a deletion must be observed, never
    // inferred from silence) — the disclosed row says why it was not
    // refreshed. nw-653's startup drift keeps it for the same reason.
    let mut unread_note_uids: HashSet<String> = existing_notes
        .iter()
        .filter(|note| !eligible_note_uids.contains(&note.uid))
        .filter(|note| {
            unreadable
                .iter()
                .any(|dir| dir.as_os_str() == "." || Path::new(&note.file_path).starts_with(dir))
        })
        .map(|note| note.uid.clone())
        .collect();
    unread_note_uids.extend(kept_unreadable_uids.iter().cloned());
    let removed_uids: std::collections::HashSet<String> = existing_notes
        .iter()
        .filter(|note| {
            !eligible_note_uids.contains(&note.uid) || oversized_note_uids.contains(&note.uid)
        })
        .filter(|note| !unread_note_uids.contains(&note.uid))
        .map(|note| note.uid.clone())
        .collect();
    let changed_uids: std::collections::HashSet<String> = candidates
        .iter()
        .filter(|candidate| candidate.changed)
        .map(|candidate| candidate.note_uid.clone())
        .collect();
    let mut delete_note_uids: Vec<String> = removed_uids.iter().cloned().collect();
    delete_note_uids.extend(
        changed_uids
            .iter()
            .filter(|uid| existing_note_uids.contains(*uid))
            .cloned(),
    );
    delete_note_uids.sort();
    delete_note_uids.dedup();

    let notes_updated = candidates
        .iter()
        .filter(|candidate| candidate.changed)
        .count();
    let notes_deleted = delete_note_uids.len();
    // nw-585: from the notes this pass re-parsed. An unchanged note's entry,
    // if any, is still true and is left alone by the merge.
    let frontmatter_unparsed: Vec<SkippedFile> = candidates
        .iter()
        .filter(|candidate| candidate.changed)
        .filter_map(|candidate| frontmatter_unparsed_row(&candidate.rel_path, &candidate.parsed))
        .collect();
    persist_skipped_notes_merge(
        store.db_path(),
        vault_root,
        &touched_paths,
        &skipped,
        &notes_near_size_limit,
        &frontmatter_unparsed,
    );
    if notes_updated == 0 && notes_deleted == 0 && vault_existed {
        // nw-587: register on the no-change path too (idempotent, no rewrite
        // when already recorded), so a vault indexed before registrations
        // existed is protected by its next refresh rather than its next edit.
        crate::vault_registration::record_for_store(
            store,
            &Vault {
                uid: v_uid.clone(),
                name: vault_name.to_string(),
                root_path: root_str.clone(),
                instance_id: instance_id.to_string(),
            },
        );
        return Ok(MarkdownSinceResult {
            vault_name: vault_name.to_string(),
            files_checked,
            notes_updated: 0,
            notes_deleted: 0,
            headings_count: 0,
            sections_count: 0,
            tags_count: 0,
            changed_note_link_edges: 0,
            notes_removed: 0,
            unresolved_link_occurrences: 0,
            unresolved_link_section_targets: 0,
            unresolved_link_targets: 0,
            publication: crate::manifest::finalize_committed_graph_mutation(store, false),
            skipped,
            notes_near_size_limit,
            frontmatter_unparsed,
            invalid_utf8_notes: Vec::new(),
            utf8_quality_complete: true,
            distinct_tags_count: 0,
            retained_unreadable,
        });
    }

    let mut affected_names = std::collections::HashSet::new();
    for note in &existing_notes {
        if changed_uids.contains(&note.uid) || removed_uids.contains(&note.uid) {
            affected_names.insert(note.uid.to_lowercase());
            let stored = note_context_from_stored(note, Vec::new());
            add_note_identity(
                &mut affected_names,
                &note.title,
                &note.file_path,
                &stored.aliases,
            );
        }
    }
    for candidate in &candidates {
        affected_names.insert(candidate.note_uid.to_lowercase());
        add_note_identity(
            &mut affected_names,
            &candidate.parsed.title,
            &candidate.rel_path,
            &candidate.parsed.aliases,
        );
    }

    let sections = store
        .list_sections_by_vault(&v_uid)
        .context("list existing vault sections")?;
    let section_note: HashMap<String, String> = sections
        .into_iter()
        .map(|section| (section.uid, section.note_uid))
        .collect();
    let note_path_by_uid: HashMap<&str, &str> = existing_notes
        .iter()
        .map(|note| (note.uid.as_str(), note.file_path.as_str()))
        .collect();
    let existing_headings = store
        .list_headings_by_vault(&v_uid)
        .context("list existing vault headings")?;
    let heading_note: HashMap<String, String> = existing_headings
        .iter()
        .map(|heading| (heading.uid.clone(), heading.note_uid.clone()))
        .collect();
    let mut affected_sources = changed_uids.clone();
    for (relation, destination) in [
        ("WIKILINK_TO_NOTE", "dst:Note"),
        ("WIKILINK_TO_HEADING", "dst:Heading"),
    ] {
        for (source_section, target, _, _, link_target) in
            store.wikilink_edges_for_vault(&v_uid, relation, destination)?
        {
            let target_note = if relation == "WIKILINK_TO_NOTE" {
                Some(target.as_str())
            } else {
                heading_note.get(&target).map(String::as_str)
            };
            let source_reference_affected = section_note
                .get(&source_section)
                .and_then(|source_uid| note_path_by_uid.get(source_uid.as_str()))
                .is_some_and(|path| {
                    wikilink_target_affected(&link_target, path, &affected_names, Some(vault_root))
                });
            if (target_note
                .is_some_and(|uid| changed_uids.contains(uid) || removed_uids.contains(uid))
                || source_reference_affected)
                && let Some(source_note) = section_note.get(&source_section)
            {
                affected_sources.insert(source_note.clone());
            }
        }
    }
    for (_, source_note, source_path, _, link_target) in store.all_unresolved_wikilinks()? {
        // The unresolved table is database-global. Only sources belonging to
        // this vault may participate in its affected-source closure; otherwise
        // a matching target added in vault A can make vault B's source appear
        // "unavailable" and abort A's refresh.
        if !existing_note_uids.contains(&source_note) {
            continue;
        }
        if wikilink_target_affected(
            &link_target,
            &source_path,
            &affected_names,
            Some(vault_root),
        ) {
            affected_sources.insert(source_note);
        }
    }
    for (source, target, _) in store.typed_note_edges()? {
        if changed_uids.contains(&source)
            || changed_uids.contains(&target)
            || removed_uids.contains(&target)
        {
            affected_sources.insert(source);
        }
    }
    for note in &existing_notes {
        if removed_uids.contains(&note.uid) || changed_uids.contains(&note.uid) {
            continue;
        }
        let context = note_context_from_stored(note, Vec::new());
        let affected = ["supersedes", "depends_on", "caused_by", "relates_to"]
            .into_iter()
            .flat_map(|key| frontmatter_list(&context.frontmatter, key))
            .any(|reference| {
                let normalized = wikilink_lookup_key(&reference);
                affected_names.contains(&normalized)
                    || affected_names
                        .iter()
                        .any(|identity| identity.ends_with(&format!("/{normalized}")))
            });
        if affected {
            affected_sources.insert(note.uid.clone());
        }
    }
    affected_sources.retain(|uid| !removed_uids.contains(uid));
    // nw-651: a kept note under an unreadable directory cannot be re-parsed,
    // so it keeps its stored body and is not rebuilt here. Its outgoing links
    // into rewritten notes may be dropped — which is exactly why the row is a
    // coverage GAP and derivation is withheld (not Current) until it is
    // readable again. Aborting the whole refresh instead would stall every
    // other note in the vault behind one unreadable directory.
    let mut affected_rows_added = false;
    for source_uid in affected_sources
        .iter()
        .filter(|uid| !changed_uids.contains(*uid) && !unread_note_uids.contains(*uid))
    {
        let Some((rel_path, abs_path)) = indexed_paths.get(source_uid) else {
            return Err(anyhow::anyhow!(
                "cannot safely rebuild affected indexed note {source_uid}; its source is ignored or unavailable"
            ));
        };
        let source = match reader.read_file(Path::new(rel_path)) {
            Ok(source) => source,
            // The watcher still lists a note whose file was renamed or
            // removed out from under an in-flight batch. Deleting that note
            // keeps the rest of the batch; aborting here is what ended the
            // watcher and left later edits unindexed.
            Err(err) if note_source_is_missing(&err) => {
                delete_note_uids.push(source_uid.clone());
                continue;
            }
            // nw-bj7i: any other read failure (typically a directory that
            // lost search permission after the last full walk, which a
            // watcher batch does not re-walk) is the case the comment above
            // describes: keep the stored body, disclose the row, and withhold
            // "derivation current" through it. The watcher keeps it owed.
            Err(err) => {
                tracing::warn!(
                    "affected indexed note {rel_path} could not be read; keeping it as last \
                     indexed: {err:#}"
                );
                if push_unread_indexed_note_row(&mut skipped, vault_root, Path::new(rel_path), &err)
                {
                    affected_rows_added = true;
                }
                retained_unreadable.push(rel_path.clone());
                continue;
            }
        };
        let parsed = parse_markdown(rel_path, &source)
            .with_context(|| format!("parse affected indexed note {rel_path}"))?;
        candidates.push(ParsedCandidate {
            rel_path: rel_path.clone(),
            abs_path: abs_path.clone(),
            note_uid: source_uid.clone(),
            parsed,
            changed: false,
            utf8_lossy: None,
        });
    }
    delete_note_uids.sort();
    delete_note_uids.dedup();
    // nw-bj7i: the rows above came after the merge; write them too. Same
    // arguments plus the new rows, so the merge's result is the one a single
    // call would have written.
    if affected_rows_added {
        persist_skipped_notes_merge(
            store.db_path(),
            vault_root,
            &touched_paths,
            &skipped,
            &notes_near_size_limit,
            &frontmatter_unparsed,
        );
    }

    let existing_tag_uids: std::collections::HashSet<String> = store
        .list_tags(Some(&v_uid))
        .context("list existing vault tags")?
        .into_iter()
        .map(|tag| tag.uid)
        .collect();
    let mut prepared = Vec::new();
    for candidate in candidates.iter().filter(|candidate| candidate.changed) {
        prepared.push(prepare_single_note(
            &v_uid,
            &candidate.note_uid,
            &candidate.abs_path,
            &candidate.rel_path,
            &candidate.parsed,
            &existing_tag_uids,
        )?);
    }

    // Resolve against the complete prospective graph with the same resolver
    // used by full indexing (path, same-folder stem, title, alias, ambiguity,
    // confidence, and heading-anchor semantics).
    let deleted_set: std::collections::HashSet<&str> =
        delete_note_uids.iter().map(String::as_str).collect();
    let prospective_uids: std::collections::HashSet<String> = existing_notes
        .iter()
        .filter(|note| !deleted_set.contains(note.uid.as_str()))
        .map(|note| note.uid.clone())
        .chain(prepared.iter().map(|graph| graph.note.uid.clone()))
        .collect();
    let mut note_contexts: Vec<NoteContext> = candidates
        .iter()
        .filter(|candidate| prospective_uids.contains(&candidate.note_uid))
        .map(note_context_from_candidate)
        .collect();
    let represented: std::collections::HashSet<String> = note_contexts
        .iter()
        .map(|context| context.note_uid.clone())
        .collect();
    let all_headings = existing_headings;
    let mut headings_by_note: HashMap<String, Vec<Heading>> = HashMap::new();
    for heading in all_headings {
        headings_by_note
            .entry(heading.note_uid.clone())
            .or_default()
            .push(heading);
    }
    for note in &existing_notes {
        if prospective_uids.contains(&note.uid) && !represented.contains(&note.uid) {
            note_contexts.push(note_context_from_stored(
                note,
                headings_by_note.remove(&note.uid).unwrap_or_default(),
            ));
        }
    }
    let lookup = WikilinkLookup::build(&note_contexts, Some(vault_root));
    let context_by_uid: HashMap<&str, &NoteContext> = note_contexts
        .iter()
        .map(|context| (context.note_uid.as_str(), context))
        .collect();
    let mut rebuild_link_source_uids = Vec::new();
    let mut wikilink_to_note = Vec::new();
    let mut wikilink_to_heading = Vec::new();
    let mut unresolved = Vec::new();
    let mut changed_wikilinks = 0usize;
    for candidate in &candidates {
        if !prospective_uids.contains(&candidate.note_uid) {
            continue;
        }
        rebuild_link_source_uids.push(candidate.note_uid.clone());
        let context = context_by_uid[&candidate.note_uid.as_str()];
        for wikilink in &context.wikilinks {
            let raw_target = wikilink_target_text(wikilink);
            // nw-344: the same silent drop as the full-index path above, and it
            // has to close on both or `--since` and a full re-index disagree
            // about the vault's own link count.
            let Some(source_section) = context.section_uids.get(wikilink.section_idx) else {
                tracing::warn!(
                    "wikilink '{}' in '{}' names section {} of {}; recording it as \
                     unresolved rather than dropping it silently",
                    wikilink.target,
                    candidate.rel_path,
                    wikilink.section_idx,
                    context.section_uids.len(),
                );
                unresolved.push((
                    format!(
                        "unresolved:{}:{}",
                        candidate.note_uid,
                        crate::hash::blake3_hex_short(&raw_target)
                    ),
                    candidate.note_uid.clone(),
                    candidate.rel_path.clone(),
                    candidate.parsed.title.clone(),
                    raw_target.clone(),
                ));
                continue;
            };
            let display = wikilink
                .display
                .clone()
                .unwrap_or_else(|| raw_target.clone());
            let resolved = lookup.resolve_wikilink(wikilink, &context.folder);
            if resolved.unresolved {
                unresolved.push((
                    format!(
                        "unresolved:{}:{}",
                        source_section,
                        crate::hash::blake3_hex_short(&raw_target)
                    ),
                    candidate.note_uid.clone(),
                    candidate.rel_path.clone(),
                    candidate.parsed.title.clone(),
                    raw_target.clone(),
                ));
            }
            for (target, confidence, heading) in resolved.targets {
                let edge = (
                    source_section.clone(),
                    target,
                    confidence,
                    display.clone(),
                    raw_target.clone(),
                );
                if heading {
                    wikilink_to_heading.push(edge);
                } else {
                    wikilink_to_note.push(edge);
                }
                if candidate.changed {
                    changed_wikilinks += 1;
                }
            }
        }
    }
    rebuild_link_source_uids.sort();
    rebuild_link_source_uids.dedup();
    let mut unresolved_seen = std::collections::HashSet::new();
    unresolved.retain(|record| unresolved_seen.insert(record.0.clone()));
    let typed_edges = derive_typed_edges(&note_contexts, &lookup)
        .into_iter()
        .filter(|edge| rebuild_link_source_uids.contains(&edge.source_uid))
        .collect::<Vec<_>>();

    let mut notes = Vec::new();
    let mut headings = Vec::new();
    let mut sections = Vec::new();
    let mut vault_note_edges = Vec::new();
    let mut note_heading_edges = Vec::new();
    let mut note_section_edges = Vec::new();
    let mut heading_section_edges = Vec::new();
    let mut heading_parent_edges = Vec::new();
    let mut tags = Vec::new();
    let mut note_tag_edges = Vec::new();
    let mut section_tag_edges = Vec::new();
    let mut tag_seen = std::collections::HashSet::new();
    let total_headings = prepared.iter().map(|graph| graph.headings.len()).sum();
    let total_sections = prepared.iter().map(|graph| graph.sections.len()).sum();
    let total_tags = prepared.iter().map(|graph| graph.tags_count).sum();
    let distinct_tags_count = prepared
        .iter()
        .flat_map(|graph| {
            graph
                .note_tag_edges
                .iter()
                .chain(graph.section_tag_edges.iter())
                .map(|(_, tag)| tag.as_str())
        })
        .collect::<HashSet<_>>()
        .len();
    for graph in prepared {
        notes.push(graph.note);
        headings.extend(graph.headings);
        sections.extend(graph.sections);
        vault_note_edges.extend(graph.vault_note_edges);
        note_heading_edges.extend(graph.note_heading_edges);
        note_section_edges.extend(graph.note_section_edges);
        heading_section_edges.extend(graph.heading_section_edges);
        heading_parent_edges.extend(graph.heading_parent_edges);
        tags.extend(
            graph
                .tags
                .into_iter()
                .filter(|tag| tag_seen.insert(tag.uid.clone())),
        );
        note_tag_edges.extend(graph.note_tag_edges);
        section_tag_edges.extend(graph.section_tag_edges);
    }
    // A replacement DETACH-deletes the incumbent Note. Preserve materialized
    // project membership for replacements, but intentionally not for notes
    // that are truly removed from the vault.
    let replacement_uids: std::collections::HashSet<&str> =
        notes.iter().map(|note| note.uid.as_str()).collect();
    let mut project_note_edges = Vec::new();
    for project in store
        .list_projects()
        .context("list materialized projects")?
    {
        for note_uid in store
            .list_project_note_uids(&project.uid)
            .with_context(|| format!("list notes for project {}", project.uid))?
        {
            if replacement_uids.contains(note_uid.as_str()) {
                project_note_edges.push((project.uid.clone(), note_uid));
            }
        }
    }
    let notes_removed = removed_uids.len();
    let unresolved_link_occurrences = unresolved.len();
    let unresolved_link_section_targets = unresolved
        .iter()
        .map(|record| record.0.as_str())
        .collect::<HashSet<_>>()
        .len();
    let unresolved_link_targets = unresolved
        .iter()
        .map(|record| (record.1.as_str(), record.4.as_str()))
        .collect::<HashSet<_>>()
        .len();
    let plan = VaultRefreshPlan {
        vault: Vault {
            uid: v_uid.clone(),
            name: vault_name.to_string(),
            root_path: root_str,
            instance_id: instance_id.to_string(),
        },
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
        wikilink_to_note,
        wikilink_to_heading,
        unresolved,
        typed_edges,
        project_note_edges,
    };
    let publication = if let Some(lease) = watch_lease {
        plan.commit_watched(store, lease)?;
        // The watcher owns one dirty marker and one publication for its batch.
        crate::manifest::finalize_committed_graph_mutation(store, false)
    } else {
        let publication = match publication_lease {
            Some(lease) => crate::manifest::begin_graph_mutation_publication_on_lease(
                store, lease, "incremental vault refresh".into(), None, false,
            )?,
            None => crate::manifest::try_begin_graph_mutation_publication(
                store, "incremental vault refresh",
            )?.ok_or_else(|| anyhow::anyhow!(
                "incremental vault refresh deferred: another publisher is active; retry after the watcher batch completes"
            ))?,
        };
        plan.commit(store, true, "atomic incremental vault refresh")?;
        publication.finish(true)?
    };
    let quality: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.changed)
        .map(|candidate| (candidate.rel_path.clone(), candidate.utf8_lossy))
        .collect();
    let mut invalid_utf8_notes: Vec<_> = quality
        .iter()
        .filter_map(|(path, quality)| (*quality == Some(true)).then_some(path.clone()))
        .collect();
    invalid_utf8_notes.sort();
    let removed: Vec<_> = existing_notes
        .iter()
        .filter(|note| removed_uids.contains(&note.uid))
        .map(|note| note.file_path.clone())
        .collect();
    crate::lossy_notes::update(
        store,
        vault_root,
        &quality,
        &removed,
        false,
        publication.generation_after,
    )
    .context("vault graph committed but decode-quality disclosure could not be persisted")?;
    // nw-587: the refresh route registers too (as does its no-change early
    // return above), so a vault first added by an older binary is recorded on
    // its next refresh.
    crate::vault_registration::record_for_store(store, &plan.vault);

    // Publication completion reconciles vectors against the committed live graph.

    Ok(MarkdownSinceResult {
        vault_name: vault_name.to_string(),
        files_checked,
        notes_updated,
        notes_deleted,
        headings_count: total_headings,
        sections_count: total_sections,
        tags_count: total_tags,
        changed_note_link_edges: changed_wikilinks,
        notes_removed,
        unresolved_link_occurrences,
        unresolved_link_section_targets,
        unresolved_link_targets,
        publication,
        skipped,
        notes_near_size_limit,
        frontmatter_unparsed,
        invalid_utf8_notes,
        utf8_quality_complete: quality.iter().all(|(_, quality)| quality.is_some()),
        distinct_tags_count,
        retained_unreadable,
    })
}

/// V1: attempts for one watched-batch transaction that collides with another
/// writer's transaction. The seven waits between them are 25, 50, 100, 200,
/// 400, 800 and 1000 ms: 2575 ms in all. The write lease is released for each
/// wait and taken again for the next attempt.
const WATCHED_COMMIT_ATTEMPTS: u32 = 8;

/// V1: whether `error` is LadybugDB refusing a second concurrent write
/// transaction, a transient condition that clears when the other one ends.
pub(crate) fn is_write_transaction_collision(error: &anyhow::Error) -> bool {
    nestweaver_store::classify_transient_condition(&format!("{error:#}"))
        == Some(nestweaver_store::TransientCondition::WriteTransactionCollision)
}

#[cfg(test)]
thread_local! {
    /// Test failpoint (V1): fail a watched batch between its two loops.
    pub(crate) static FAIL_AFTER_FIRST_WATCHED_LOOP: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Test override (V1) of [`WATCHED_COMMIT_ATTEMPTS`].
    pub(crate) static WATCHED_COMMIT_ATTEMPTS_OVERRIDE: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
    /// Test failpoint (V1): let this many watched transactions commit, then
    /// report every later one as a write-transaction collision.
    pub(crate) static COLLIDE_AFTER_WATCHED_COMMITS: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
    /// Test hook (nw-0rmg): called in `refresh_watched_paths` after each
    /// queue item, with how many items have been visited, so a test can move
    /// the vault root part-way through a batch.
    #[allow(clippy::type_complexity)]
    pub(crate) static AFTER_WATCHED_PATH: std::cell::RefCell<Option<Box<dyn FnMut(usize)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs [`AFTER_WATCHED_PATH`] on this thread and clears it on drop, so
/// a failing test cannot leave the hook armed.
#[cfg(test)]
pub(crate) struct AfterWatchedPathHook;

#[cfg(test)]
impl AfterWatchedPathHook {
    pub(crate) fn install(hook: impl FnMut(usize) + 'static) -> Self {
        AFTER_WATCHED_PATH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Self
    }
}

#[cfg(test)]
impl Drop for AfterWatchedPathHook {
    fn drop(&mut self) {
        AFTER_WATCHED_PATH.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

/// Fully prepared before the first destructive write. The ordinary refresh
/// commits it atomically; watching preserves per-file admission fairness and
/// reconciles affected source links only after all target identities exist.
#[derive(Clone)]
struct VaultRefreshPlan {
    vault: Vault,
    delete_note_uids: Vec<String>,
    rebuild_link_source_uids: Vec<String>,
    notes: Vec<Note>,
    headings: Vec<Heading>,
    sections: Vec<Section>,
    vault_note_edges: Vec<(String, String)>,
    note_heading_edges: Vec<(String, String)>,
    note_section_edges: Vec<(String, String)>,
    heading_section_edges: Vec<(String, String)>,
    heading_parent_edges: Vec<(String, String)>,
    note_tag_edges: Vec<(String, String)>,
    section_tag_edges: Vec<(String, String)>,
    project_note_edges: Vec<(String, String)>,
    tags: Vec<Tag>,
    wikilink_to_note: Vec<(String, String, f32, String, String)>,
    wikilink_to_heading: Vec<(String, String, f32, String, String)>,
    unresolved: Vec<(String, String, String, String, String)>,
    typed_edges: Vec<ResolvedEdge>,
}

impl VaultRefreshPlan {
    fn commit(
        &self,
        store: &GraphStore,
        prune_tags: bool,
        context: &'static str,
    ) -> Result<(), anyhow::Error> {
        let note_links: Vec<_> = self
            .wikilink_to_note
            .iter()
            .map(|(s, t, c, d, l)| (s.as_str(), t.as_str(), *c, d.as_str(), l.as_str()))
            .collect();
        let heading_links: Vec<_> = self
            .wikilink_to_heading
            .iter()
            .map(|(s, t, c, d, l)| (s.as_str(), t.as_str(), *c, d.as_str(), l.as_str()))
            .collect();
        store
            .incremental_vault_refresh_with_tag_cleanup(
                &self.vault,
                &self.delete_note_uids,
                &self.rebuild_link_source_uids,
                &self.notes,
                &self.headings,
                &self.sections,
                &string_edge_refs(&self.vault_note_edges),
                &string_edge_refs(&self.note_heading_edges),
                &string_edge_refs(&self.note_section_edges),
                &string_edge_refs(&self.heading_section_edges),
                &string_edge_refs(&self.heading_parent_edges),
                &self.tags,
                &string_edge_refs(&self.note_tag_edges),
                &string_edge_refs(&self.section_tag_edges),
                &note_links,
                &heading_links,
                &self.unresolved,
                &self.typed_edges,
                &string_edge_refs(&self.project_note_edges),
                prune_tags,
            )
            .context(context)
    }

    fn empty(&self) -> Self {
        Self {
            vault: self.vault.clone(),
            delete_note_uids: Vec::new(),
            rebuild_link_source_uids: Vec::new(),
            notes: Vec::new(),
            headings: Vec::new(),
            sections: Vec::new(),
            vault_note_edges: Vec::new(),
            note_heading_edges: Vec::new(),
            note_section_edges: Vec::new(),
            heading_section_edges: Vec::new(),
            heading_parent_edges: Vec::new(),
            tags: Vec::new(),
            note_tag_edges: Vec::new(),
            section_tag_edges: Vec::new(),
            wikilink_to_note: Vec::new(),
            wikilink_to_heading: Vec::new(),
            unresolved: Vec::new(),
            typed_edges: Vec::new(),
            project_note_edges: Vec::new(),
        }
    }

    fn commit_watched(
        &self,
        store: &GraphStore,
        lease: &WatchLeaseAcquirer<'_>,
    ) -> Result<(), anyhow::Error> {
        // V1: the batch is many transactions, not one. Record every path it
        // will touch as owed before the first destructive write, and settle
        // them only once the link loop has completed, so a failure between
        // transactions is replayed (startup and the watcher retry replay owed
        // paths) and disclosed instead of silently stranding a note.
        let vault_root = Path::new(&self.vault.root_path);
        let owed_paths = self.watched_note_paths(store)?;
        record_vault_wikilink_debt(store.db_path(), vault_root, &owed_paths);
        // Each transaction installs a complete note, and can yield to another
        // admitted writer before the next file. No source reads under the gate.
        let mut changed: Vec<_> = self
            .delete_note_uids
            .iter()
            .cloned()
            .chain(self.notes.iter().map(|n| n.uid.clone()))
            .collect();
        changed.sort();
        changed.dedup();
        // V1: a note's own outbound links go in with it, except links to a
        // note of this batch that is not installed yet: its own transaction
        // DETACH-deletes and reinstalls it, which would drop the edge. Those
        // few wait for the link loop below.
        let mut uninstalled: HashSet<String> = changed.iter().cloned().collect();
        let heading_notes: HashMap<&str, &str> = self
            .headings
            .iter()
            .map(|h| (h.uid.as_str(), h.note_uid.as_str()))
            .collect();
        let mut inserted_tags = HashSet::new();
        for uid in changed {
            uninstalled.remove(&uid);
            let mut part = self.empty();
            part.delete_note_uids = self
                .delete_note_uids
                .iter()
                .filter(|n| **n == uid)
                .cloned()
                .collect();
            part.notes = self
                .notes
                .iter()
                .filter(|n| n.uid == uid)
                .cloned()
                .collect();
            part.headings = self
                .headings
                .iter()
                .filter(|h| h.note_uid == uid)
                .cloned()
                .collect();
            part.sections = self
                .sections
                .iter()
                .filter(|s| s.note_uid == uid)
                .cloned()
                .collect();
            let headings: HashSet<_> = part.headings.iter().map(|h| h.uid.as_str()).collect();
            let sections: HashSet<_> = part.sections.iter().map(|s| s.uid.as_str()).collect();
            part.vault_note_edges = self
                .vault_note_edges
                .iter()
                .filter(|(_, n)| *n == uid)
                .cloned()
                .collect();
            part.note_heading_edges = self
                .note_heading_edges
                .iter()
                .filter(|(n, _)| *n == uid)
                .cloned()
                .collect();
            part.note_section_edges = self
                .note_section_edges
                .iter()
                .filter(|(n, _)| *n == uid)
                .cloned()
                .collect();
            part.heading_section_edges = self
                .heading_section_edges
                .iter()
                .filter(|(h, _)| headings.contains(h.as_str()))
                .cloned()
                .collect();
            part.heading_parent_edges = self
                .heading_parent_edges
                .iter()
                .filter(|(h, _)| headings.contains(h.as_str()))
                .cloned()
                .collect();
            part.note_tag_edges = self
                .note_tag_edges
                .iter()
                .filter(|(n, _)| *n == uid)
                .cloned()
                .collect();
            part.section_tag_edges = self
                .section_tag_edges
                .iter()
                .filter(|(s, _)| sections.contains(s.as_str()))
                .cloned()
                .collect();
            let tags: HashSet<_> = part
                .note_tag_edges
                .iter()
                .chain(part.section_tag_edges.iter())
                .map(|(_, t)| t.as_str())
                .collect();
            part.tags = self
                .tags
                .iter()
                .filter(|t| tags.contains(t.uid.as_str()) && !inserted_tags.contains(&t.uid))
                .cloned()
                .collect();
            part.project_note_edges = self
                .project_note_edges
                .iter()
                .filter(|(_, n)| *n == uid)
                .cloned()
                .collect();
            let installed = |target: &str| !uninstalled.contains(target);
            part.wikilink_to_note = self
                .wikilink_to_note
                .iter()
                .filter(|(s, t, ..)| sections.contains(s.as_str()) && installed(t))
                .cloned()
                .collect();
            part.wikilink_to_heading = self
                .wikilink_to_heading
                .iter()
                .filter(|(s, t, ..)| {
                    sections.contains(s.as_str())
                        && heading_notes
                            .get(t.as_str())
                            .is_none_or(|note| installed(note))
                })
                .cloned()
                .collect();
            part.unresolved = self
                .unresolved
                .iter()
                .filter(|(_, n, ..)| *n == uid)
                .cloned()
                .collect();
            part.typed_edges = self
                .typed_edges
                .iter()
                .filter(|e| e.source_uid == uid && installed(&e.target_uid))
                .cloned()
                .collect();
            // Orphan cleanup is deferred: a later prepared note may reuse a
            // preexisting tag not included in its new-tag insertion list.
            part.commit_watched_part(store, lease)?;
            inserted_tags.extend(part.tags.iter().map(|tag| tag.uid.clone()));
        }
        #[cfg(test)]
        if FAIL_AFTER_FIRST_WATCHED_LOOP.with(|fail| fail.replace(false)) {
            anyhow::bail!("injected failure after the first watched loop");
        }
        // Unchanged affected sources retain their own nodes and tags. Replace
        // just their outgoing relationship rows, one source transaction at a time.
        for uid in &self.rebuild_link_source_uids {
            let mut part = self.empty();
            part.rebuild_link_source_uids.push(uid.clone());
            let sections: HashSet<_> = store
                .sections_in_note(uid)?
                .into_iter()
                .map(|s| s.uid)
                .collect();
            part.wikilink_to_note = self
                .wikilink_to_note
                .iter()
                .filter(|(s, ..)| sections.contains(s))
                .cloned()
                .collect();
            part.wikilink_to_heading = self
                .wikilink_to_heading
                .iter()
                .filter(|(s, ..)| sections.contains(s))
                .cloned()
                .collect();
            part.unresolved = self
                .unresolved
                .iter()
                .filter(|(_, n, ..)| n == uid)
                .cloned()
                .collect();
            part.typed_edges = self
                .typed_edges
                .iter()
                .filter(|e| &e.source_uid == uid)
                .cloned()
                .collect();
            part.commit_watched_part(store, lease)?;
        }
        clear_vault_wikilink_debt(store.db_path(), vault_root, &owed_paths);
        Ok(())
    }

    /// Absolute paths of every note this watched batch writes: changed and
    /// removed notes, and the unchanged sources whose links it rebuilds.
    fn watched_note_paths(&self, store: &GraphStore) -> Result<Vec<PathBuf>, anyhow::Error> {
        let vault_root = Path::new(&self.vault.root_path);
        let mut relative: HashSet<String> =
            self.notes.iter().map(|n| n.file_path.clone()).collect();
        let known: HashSet<&str> = self.notes.iter().map(|n| n.uid.as_str()).collect();
        let mut lookup: Vec<String> = self
            .delete_note_uids
            .iter()
            .chain(self.rebuild_link_source_uids.iter())
            .filter(|uid| !known.contains(uid.as_str()))
            .cloned()
            .collect();
        lookup.sort();
        lookup.dedup();
        if !lookup.is_empty() {
            relative.extend(
                store
                    .lookup_notes_by_uids(&lookup)
                    .context("look up the notes a watched batch rewrites")?
                    .into_iter()
                    .map(|n| n.file_path),
            );
        }
        let mut paths: Vec<PathBuf> = relative.iter().map(|p| vault_root.join(p)).collect();
        paths.sort();
        Ok(paths)
    }

    /// One watched-batch transaction, under its own write lease. V1:
    /// LadybugDB allows one write transaction at a time, so a writer outside
    /// the gate can make `BEGIN` fail; that is retried with backoff rather
    /// than ending the watcher. The lease is dropped before each backoff
    /// sleep, so the wait does not block other admitted writers.
    fn commit_watched_part(
        &self,
        store: &GraphStore,
        lease: &WatchLeaseAcquirer<'_>,
    ) -> Result<(), anyhow::Error> {
        let mut delay = std::time::Duration::from_millis(25);
        let mut attempt = 1;
        #[cfg(test)]
        let max_attempts = WATCHED_COMMIT_ATTEMPTS_OVERRIDE
            .with(std::cell::Cell::get)
            .unwrap_or(WATCHED_COMMIT_ATTEMPTS);
        #[cfg(not(test))]
        let max_attempts = WATCHED_COMMIT_ATTEMPTS;
        loop {
            #[cfg(test)]
            if let Some(remaining) = COLLIDE_AFTER_WATCHED_COMMITS.with(std::cell::Cell::get) {
                if remaining == 0 {
                    return Err(anyhow::anyhow!(
                        "watched vault refresh (per-note transactions): Cannot start a new \
                         write transaction in the system. Only one write transaction at a \
                         time is allowed in the system."
                    ));
                }
                COLLIDE_AFTER_WATCHED_COMMITS.with(|c| c.set(Some(remaining - 1)));
            }
            let committed = {
                let _lease = lease()?;
                self.commit(
                    store,
                    false,
                    "watched vault refresh (per-note transactions)",
                )
            };
            match committed {
                Err(error) if attempt < max_attempts && is_write_transaction_collision(&error) => {
                    tracing::warn!(
                        attempt,
                        retry_in_ms = delay.as_millis() as u64,
                        error = %format_args!("{error:#}"),
                        "watched vault transaction collided with another writer; retrying"
                    );
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(std::time::Duration::from_secs(1));
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

struct PreparedNoteGraph {
    note: Note,
    headings: Vec<Heading>,
    sections: Vec<Section>,
    vault_note_edges: Vec<(String, String)>,
    note_heading_edges: Vec<(String, String)>,
    note_section_edges: Vec<(String, String)>,
    heading_section_edges: Vec<(String, String)>,
    heading_parent_edges: Vec<(String, String)>,
    tags: Vec<Tag>,
    note_tag_edges: Vec<(String, String)>,
    section_tag_edges: Vec<(String, String)>,
    tags_count: usize,
}

struct ParsedCandidate {
    rel_path: String,
    abs_path: PathBuf,
    note_uid: String,
    parsed: ParsedNote,
    changed: bool,
    utf8_lossy: Option<bool>,
}

fn add_note_identity(
    identities: &mut HashSet<String>,
    title: &str,
    path: &str,
    aliases: &[String],
) {
    identities.insert(wikilink_lookup_key(title));
    let normalized = wikilink_lookup_key(path);
    identities.insert(normalized.clone());
    if let Some(without_extension) = normalized
        .strip_suffix(".md")
        .or_else(|| normalized.strip_suffix(".markdown"))
    {
        identities.insert(without_extension.to_string());
    }
    if let Some(stem) = Path::new(path).file_stem().and_then(|stem| stem.to_str()) {
        identities.insert(wikilink_lookup_key(stem));
    }
    identities.extend(aliases.iter().map(|alias| wikilink_lookup_key(alias)));
}

fn note_context_from_candidate(candidate: &ParsedCandidate) -> NoteContext {
    let heading_uids: Vec<String> = candidate
        .parsed
        .headings
        .iter()
        .map(|heading| heading_uid(&candidate.note_uid, &heading.slug, heading.start_line))
        .collect();
    let section_uids = candidate
        .parsed
        .sections
        .iter()
        .map(|section| {
            let hash = crate::hash::blake3_hex(&section.text);
            section_uid(&candidate.note_uid, section.start_line, &hash[..12])
        })
        .collect();
    NoteContext {
        note_uid: candidate.note_uid.clone(),
        rel_path: candidate.rel_path.clone(),
        title: candidate.parsed.title.clone(),
        folder: Path::new(&candidate.rel_path)
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        aliases: candidate.parsed.aliases.clone(),
        heading_uids,
        heading_slugs: candidate
            .parsed
            .headings
            .iter()
            .map(|heading| heading.slug.clone())
            .collect(),
        heading_levels: candidate
            .parsed
            .headings
            .iter()
            .map(|heading| heading.level)
            .collect(),
        heading_texts: candidate
            .parsed
            .headings
            .iter()
            .map(|heading| heading.text.clone())
            .collect(),
        section_uids,
        wikilinks: candidate.parsed.wikilinks.clone(),
        tags: candidate.parsed.tags.clone(),
        frontmatter: candidate.parsed.frontmatter.clone(),
        section_heading_text: candidate
            .parsed
            .sections
            .iter()
            .map(|section| {
                section
                    .heading_idx
                    .and_then(|index| candidate.parsed.headings.get(index))
                    .map(|heading| heading.text.to_lowercase())
            })
            .collect(),
        block_ids: Some(note_block_ids(&candidate.parsed)),
    }
}

fn note_context_from_stored(note: &Note, mut headings: Vec<Heading>) -> NoteContext {
    // The store returns headings in scan order; the ancestor walk needs
    // document order.
    headings.sort_by(|a, b| (a.start_line, &a.uid).cmp(&(b.start_line, &b.uid)));
    let frontmatter = note
        .frontmatter
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or(serde_json::Value::Null);
    let mut aliases = Vec::new();
    for key in ["alias", "aliases"] {
        if let Some(value) = frontmatter.get(key) {
            match value {
                serde_json::Value::Array(values) => aliases.extend(
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_owned)),
                ),
                serde_json::Value::String(value) => aliases.push(value.clone()),
                _ => {}
            }
        }
    }
    aliases = aliases
        .into_iter()
        .map(|alias| alias.trim().to_string())
        .filter(|alias| !alias.is_empty())
        .collect();
    aliases.sort();
    aliases.dedup();
    NoteContext {
        note_uid: note.uid.clone(),
        rel_path: note.file_path.clone(),
        title: note.title.clone(),
        folder: Path::new(&note.file_path)
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        aliases,
        heading_uids: headings.iter().map(|heading| heading.uid.clone()).collect(),
        heading_slugs: headings
            .iter()
            .map(|heading| heading.slug.clone())
            .collect(),
        heading_levels: headings.iter().map(|heading| heading.level).collect(),
        heading_texts: headings
            .iter()
            .map(|heading| heading.text.clone())
            .collect(),
        section_uids: Vec::new(),
        wikilinks: Vec::new(),
        tags: Vec::new(),
        frontmatter,
        section_heading_text: Vec::new(),
        block_ids: None,
    }
}

fn string_edge_refs(edges: &[(String, String)]) -> Vec<(&str, &str)> {
    edges
        .iter()
        .map(|(left, right)| (left.as_str(), right.as_str()))
        .collect()
}

/// Prepare one replacement note without mutating the graph. All preparations
/// complete before the incremental refresh opens its single transaction.
fn prepare_single_note(
    v_uid: &str,
    n_uid: &str,
    path: &Path,
    rel_path: &str,
    parsed: &ParsedNote,
    existing_tag_uids: &std::collections::HashSet<String>,
) -> Result<PreparedNoteGraph, anyhow::Error> {
    let frontmatter_json = if parsed
        .frontmatter
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        serde_json::to_string(&parsed.frontmatter).ok()
    } else {
        None
    };

    let (created_at, modified_at) = match std::fs::metadata(path) {
        Ok(meta) => {
            let c = meta.created().ok().and_then(format_system_time);
            let m = meta.modified().ok().and_then(format_modified_system_time);
            (c, m)
        }
        Err(_) => (None, None),
    };

    let note = Note {
        uid: n_uid.to_string(),
        vault_uid: v_uid.to_string(),
        file_path: rel_path.to_string(),
        title: parsed.title.clone(),
        note_kind: parsed.note_kind,
        word_count: parsed.word_count,
        content_hash: parsed.content_hash.clone(),
        frontmatter_raw: parsed.frontmatter_raw.clone(),
        frontmatter: frontmatter_json,
        created_at,
        modified_at,
        pagerank_score: None,
        embedding: None,
    };

    // Headings.
    let heading_uids: Vec<String> = parsed
        .headings
        .iter()
        .map(|h| heading_uid(n_uid, &h.slug, h.start_line))
        .collect();
    let headings: Vec<Heading> = parsed
        .headings
        .iter()
        .enumerate()
        .map(|(idx, h)| Heading {
            uid: heading_uids[idx].clone(),
            note_uid: n_uid.to_string(),
            level: h.level,
            text: h.text.clone(),
            slug: h.slug.clone(),
            start_line: h.start_line,
            end_line: h.end_line,
            content_hash: crate::hash::blake3_hex_short(&h.text),
            embedding: None,
        })
        .collect();
    let nh_edges: Vec<(String, String)> = heading_uids
        .iter()
        .map(|h| (n_uid.to_string(), h.clone()))
        .collect();

    let mut parent_edges: Vec<(String, String)> = Vec::new();
    for (idx, h) in parsed.headings.iter().enumerate() {
        for prev in (0..idx).rev() {
            if parsed.headings[prev].level < h.level {
                parent_edges.push((heading_uids[idx].clone(), heading_uids[prev].clone()));
                break;
            }
        }
    }

    // Sections.
    let mut section_uids: Vec<String> = Vec::with_capacity(parsed.sections.len());
    let mut sections: Vec<Section> = Vec::with_capacity(parsed.sections.len());
    let mut ns_edges: Vec<(String, String)> = Vec::new();
    let mut hs_edges: Vec<(String, String)> = Vec::new();
    for sec in &parsed.sections {
        let text_hash = crate::hash::blake3_hex(&sec.text);
        let s_uid = section_uid(n_uid, sec.start_line, &text_hash[..12]);
        let word_count = u32::try_from(sec.text.split_whitespace().count()).unwrap_or(u32::MAX);
        let heading_link = sec.heading_idx.map(|i| heading_uids[i].clone());
        sections.push(Section {
            uid: s_uid.clone(),
            note_uid: n_uid.to_string(),
            heading_uid: heading_link.clone(),
            start_line: sec.start_line,
            end_line: sec.end_line,
            text_hash,
            text_content: sec.text.clone(),
            word_count,
            pagerank_score: None,
        });
        ns_edges.push((n_uid.to_string(), s_uid.clone()));
        if let Some(h_uid) = heading_link {
            hs_edges.push((h_uid, s_uid.clone()));
        }
        section_uids.push(s_uid);
    }

    // Tags.
    let mut local_tag_uids: HashMap<String, String> = HashMap::new();
    let mut new_tag_nodes: Vec<Tag> = Vec::new();
    let mut note_tag_edges: Vec<(String, String)> = Vec::new();
    let mut section_tag_edges: Vec<(String, String)> = Vec::new();

    for raw in &parsed.tags {
        let canonical = raw.name.to_lowercase();
        let t_uid = local_tag_uids
            .entry(canonical.clone())
            .or_insert_with(|| {
                let uid = tag_uid(v_uid, &canonical);
                new_tag_nodes.push(Tag {
                    uid: uid.clone(),
                    vault_uid: v_uid.to_string(),
                    name: canonical.clone(),
                });
                uid
            })
            .clone();
        match (raw.source, raw.section_idx) {
            (TagSource::Frontmatter, _) => {
                note_tag_edges.push((n_uid.to_string(), t_uid));
            }
            (TagSource::Inline, Some(idx)) if idx < section_uids.len() => {
                section_tag_edges.push((section_uids[idx].clone(), t_uid));
            }
            _ => {
                note_tag_edges.push((n_uid.to_string(), t_uid));
            }
        }
    }
    new_tag_nodes.retain(|tag| !existing_tag_uids.contains(&tag.uid));
    let tags_count = local_tag_uids.len();
    Ok(PreparedNoteGraph {
        note,
        headings,
        sections,
        vault_note_edges: vec![(v_uid.to_string(), n_uid.to_string())],
        note_heading_edges: nh_edges,
        note_section_edges: ns_edges,
        heading_section_edges: hs_edges,
        heading_parent_edges: parent_edges,
        tags: new_tag_nodes,
        note_tag_edges,
        section_tag_edges,
        tags_count,
    })
}

fn index_into_store(
    reader: &dyn crate::content_reader::ContentReader,
    store: &GraphStore,
    instance_id: &str,
    vault_name: &str,
    ignore_set: &GlobSet,
) -> Result<MarkdownRefreshResult, anyhow::Error> {
    index_into_store_with_write_gate(
        reader,
        store,
        instance_id,
        vault_name,
        ignore_set,
        None,
        || Ok::<_, anyhow::Error>(()),
    )
}

/// Core markdown indexer. The expensive scan and parse passes run *off* the
/// caller's write gate; only the database writes — vault upsert, tag/bulk
/// inserts, and the optional repo-SHA recording — are performed under
/// `acquire_write_guard` (nw-006). This mirrors the code path's
/// `index_into_store_with_write_gate` in `index.rs`, which likewise builds
/// off-lock and acquires the gate just before its write phase.
///
/// `record_repo_sha` is `Some(sha)` only for the server-mode vault path, where
/// `vault_name` is the repo URL: it upserts the repo's `Repo` node with that
/// SHA (nw-003) so an unchanged vault is skipped on the next poll. For
/// local-directory vaults (which have no remote SHA) it is `None`.
fn index_into_store_with_write_gate<G, F>(
    reader: &dyn crate::content_reader::ContentReader,
    store: &GraphStore,
    instance_id: &str,
    vault_name: &str,
    ignore_set: &GlobSet,
    record_repo_sha: Option<&str>,
    acquire_write_guard: F,
) -> Result<MarkdownRefreshResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    index_into_store_with_write_gate_cancellable(
        reader,
        store,
        instance_id,
        vault_name,
        ignore_set,
        record_repo_sha,
        None,
        acquire_write_guard,
    )
}

/// Marker error: a vault index observed its cancellation flag before it
/// started publishing (nw-977, nw-1018). Nothing was written, no gate, publication lease or
/// reserve is held, and the search/code-link debt the caller recorded for the
/// attempt is the caller's to settle.
#[derive(Debug, thiserror::Error)]
#[error("vault index cancelled before publishing; nothing was written")]
pub struct VaultIndexCancelled;

fn cancel_requested(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn ensure_not_cancelled(cancel: Option<&AtomicBool>) -> Result<(), anyhow::Error> {
    if cancel_requested(cancel) {
        return Err(VaultIndexCancelled.into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn index_into_store_with_write_gate_cancellable<G, F>(
    reader: &dyn crate::content_reader::ContentReader,
    store: &GraphStore,
    instance_id: &str,
    vault_name: &str,
    ignore_set: &GlobSet,
    record_repo_sha: Option<&str>,
    cancel: Option<&AtomicBool>,
    acquire_write_guard: F,
) -> Result<MarkdownRefreshResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    index_into_store_with_write_gate_attempt(
        reader,
        store,
        instance_id,
        vault_name,
        ignore_set,
        record_repo_sha,
        cancel,
        acquire_write_guard,
        0,
    )
}

/// How many times a full refresh rescans the vault because another writer
/// (a watcher batch, a concurrent refresh) owned publication or advanced the
/// graph between the off-gate scan and the gated write. Each rescan is a full
/// parse of the vault, so this is bounded: under a persistently busy writer
/// the refresh fails with a named error instead of rescanning forever.
const MAX_FULL_REFRESH_RESCANS: u32 = 3;

/// Retry a full refresh after a concurrent writer invalidated its off-gate
/// snapshot, or fail once [`MAX_FULL_REFRESH_RESCANS`] rescans are spent. Every
/// rescan is logged with the generation delta so a livelock is visible.
#[allow(clippy::too_many_arguments)]
fn rescan_after_concurrent_writer<G, F>(
    reason: &'static str,
    reader: &dyn crate::content_reader::ContentReader,
    store: &GraphStore,
    instance_id: &str,
    vault_name: &str,
    ignore_set: &GlobSet,
    record_repo_sha: Option<&str>,
    cancel: Option<&AtomicBool>,
    acquire_write_guard: F,
    attempt: u32,
    snapshot_generation: u64,
) -> Result<MarkdownRefreshResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    let next = attempt + 1;
    let current_generation = store.graph_generation();
    if next > MAX_FULL_REFRESH_RESCANS {
        anyhow::bail!(
            "vault refresh for {vault_name} could not publish after {MAX_FULL_REFRESH_RESCANS} \
             rescans: {reason} each time (graph generation {snapshot_generation} -> \
             {current_generation}). Another writer is continuously busy; retry once it is idle"
        );
    }
    tracing::info!(
        vault = vault_name,
        attempt = next,
        max = MAX_FULL_REFRESH_RESCANS,
        snapshot_generation,
        current_generation,
        "full refresh rescanning the vault: {reason}"
    );
    index_into_store_with_write_gate_attempt(
        reader,
        store,
        instance_id,
        vault_name,
        ignore_set,
        record_repo_sha,
        cancel,
        acquire_write_guard,
        next,
    )
}

#[allow(clippy::too_many_arguments)]
fn index_into_store_with_write_gate_attempt<G, F>(
    reader: &dyn crate::content_reader::ContentReader,
    store: &GraphStore,
    instance_id: &str,
    vault_name: &str,
    ignore_set: &GlobSet,
    record_repo_sha: Option<&str>,
    cancel: Option<&AtomicBool>,
    mut acquire_write_guard: F,
    attempt: u32,
) -> Result<MarkdownRefreshResult, anyhow::Error>
where
    F: FnMut() -> Result<G, anyhow::Error>,
{
    // nw-977: cancellation is honoured only BEFORE the write gate is taken
    // (here, in the parse waits, after the parse, around the write-headroom
    // reserve, and immediately before each gate acquisition). Once
    // `acquire_write_guard` has returned, `cancel` is never read again: a
    // started publication runs to completion or rolls back as it always did.
    ensure_not_cancelled(cancel)?;
    let started = Instant::now();
    let snapshot_generation = store.graph_generation();
    let snapshot_publication_revision = store.index_publication_revision();

    // The caller canonicalizes vault_root before constructing the reader, so
    // reader.root() is already canonical — agreeing with the watcher (which
    // sees canonical paths from FSEvents on macOS).
    let vault_root = reader.root();
    let root_str = vault_root.to_string_lossy().into_owned();
    let v_uid = vault_uid(instance_id, &root_str);
    let vault_name =
        &crate::vault_registration::effective_vault_name(store, &v_uid, vault_name, vault_root);
    refuse_unstorable_vault_name(vault_name, vault_root)?;
    // nw-608: before any scan work. The server-mode route names a vault by its
    // repo URL and roots it at a bare clone, so it is not a local registration.
    if record_repo_sha.is_none() {
        crate::vault_registration::refuse_new_local_vault(
            store,
            &v_uid,
            vault_name,
            vault_root,
            instance_id,
        )?;
    }

    // The Vault node is upserted later, under the write gate, alongside the
    // bulk commit (see "gated write region" below). Computing v_uid here is a
    // pure operation that does not touch the store.

    // ── Phase 1: Scan notes ───────────────────────────────────────────────
    let scan_pb = ProgressBar::new_spinner();
    scan_pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    scan_pb.set_message("Scanning notes...");

    /// Per-file data collected during the scan phase.
    struct ScannedNote {
        rel_path: PathBuf,
    }

    let mut scanned_notes: Vec<ScannedNote> = Vec::new();
    let mut skipped: Vec<SkippedFile> = Vec::new();
    let mut notes_near_size_limit: Vec<NearLimitNote> = Vec::new();
    let note_limit_bytes = reader.max_source_file_bytes();

    // SECURITY: FilesystemReader::list_files() uses follow_links(false)
    // and only returns entries where file_type().is_file() == true,
    // so symlinks (including those pointing outside the vault) are never
    // read. They are not silent: the walk records each one as a
    // `SYMLINK_REASON` row, disclosed by `disclose_vault_prunes` below.
    let all_files = reader.list_files()?;

    // nw-196/nw-436/nw-437: DRAIN THE SAME PRUNE RECORDER `index.rs`'s code
    // path reads. Before this, a directory or file this reader's walk pruned
    // (a vault `SKIP_DIRS` name, or a `[[repos]] exclude` glob) was invisible
    // to the vault indexer: `FilesystemReader::skipped_dirs()` existed and was
    // populated, but nothing on this path ever called it, so a pruned
    // directory vanished from a vault with no trace — `Indexed 0 notes`,
    // exit 0, and no `Coverage DEGRADED` line, the exact shape nw-436 was
    // filed from. `disclose_pruned_dir` is `index.rs`'s existing builder
    // (made `pub(crate)` for this), shared rather than re-implemented so the
    // two commands cannot disagree about the same vault. MUST STAY
    // IMMEDIATELY AFTER `list_files`, for the same reason `index.rs`'s drain
    // does: the recorder is cleared at the top of every `list_files` call.
    skipped.extend(disclose_vault_prunes(reader, ignore_set));

    // nw-651: RETAIN WHAT COULD NOT BE READ. The write below is a TOTAL
    // replacement (`bulk_vault_reindex_write`), so a note under a directory
    // this walk could not read never reaches the new set and would be
    // cascade-deleted — inferred, not observed, which nw-287's empty-scan
    // guard does not cover. For an already-indexed vault, hand the run to the
    // `--since` route at the epoch instead: it re-parses every readable note,
    // deletes only removals it observed, keeps the unreadable directory's
    // notes, and discloses the same row. A first index has nothing to retain,
    // and the server-mode repo path (`record_repo_sha`) reads a bare clone.
    if record_repo_sha.is_none()
        && !unreadable_dirs(reader).is_empty()
        && store.lookup_vault(&v_uid).is_ok()
    {
        scan_pb.finish_and_clear();
        let (_write_guard, publication_lease) = loop {
            ensure_not_cancelled(cancel)?;
            let guard = acquire_write_guard()?;
            if let Some(lease) = store.try_acquire_index_publication_lease()? {
                break (guard, lease);
            }
            drop(guard);
            // nw-1018: a cancel must end the wait, not outlast the owner.
            if !store.wait_until_index_publication_unowned_or(&|| cancel_requested(cancel)) {
                return Err(VaultIndexCancelled.into());
            }
        };
        let mut since = index_markdown_since_with_reader_mode(
            store,
            reader,
            instance_id,
            vault_name,
            std::time::SystemTime::UNIX_EPOCH,
            ignore_set,
            None,
            Some(publication_lease),
        )?;
        // nw-kqpx: the since route drops `.brainignore` matches without a
        // row. A full index lists each one (the loop below), and the replace
        // that follows would otherwise erase the row the last full index
        // wrote. Same rule and wording as that loop.
        for rel_path in &all_files {
            if vault_note_eligibility(rel_path, reader, ignore_set) == VaultNoteEligibility::Ignored
            {
                since.skipped.push(SkippedFile::new(
                    rel_path.to_string_lossy().into_owned(),
                    SkipReasonCode::Ignored,
                    BRAINIGNORE_SKIP_REASON,
                ));
            }
        }
        // Full-index semantics for the sidecar: this run's skips replace the
        // vault's previous ones rather than merging with them.
        persist_skipped_notes_replace(
            store.db_path(),
            vault_root,
            &since.skipped,
            &since.notes_near_size_limit,
            &since.frontmatter_unparsed,
        );
        return Ok(MarkdownRefreshResult {
            index: MarkdownIndexResult {
                vault_uid: v_uid,
                vault_name: vault_name.to_string(),
                notes_count: since.notes_updated,
                headings_count: since.headings_count,
                sections_count: since.sections_count,
                // nw-kqpx: the vault's distinct tags, as the full route
                // counts them, not the since route's per-note sum.
                tags_count: since.distinct_tags_count,
                resolved_link_edges: since.changed_note_link_edges,
                unresolved_link_occurrences: since.unresolved_link_occurrences,
                unresolved_link_section_targets: since.unresolved_link_section_targets,
                unresolved_link_targets: since.unresolved_link_targets,
                skipped: since.skipped,
                frontmatter_unparsed: since.frontmatter_unparsed,
            },
            notes_deleted: since.notes_removed,
            publication: since.publication,
            notes_near_size_limit: since.notes_near_size_limit,
            invalid_utf8_notes: since.invalid_utf8_notes,
            utf8_quality_complete: since.utf8_quality_complete,
        });
    }

    for rel_path in all_files {
        // nw-653: the shared eligibility rule (vault skip dirs such as
        // .obsidian/.trash, then .brainignore).
        let rel_str = rel_path.to_string_lossy();
        match vault_note_eligibility(&rel_path, reader, ignore_set) {
            VaultNoteEligibility::NotANote => continue,
            VaultNoteEligibility::Ignored => {
                skipped.push(SkippedFile::new(
                    rel_str.into_owned(),
                    SkipReasonCode::Ignored,
                    BRAINIGNORE_SKIP_REASON,
                ));
                continue;
            }
            VaultNoteEligibility::Eligible => {}
        }

        // Size guard.
        if let Ok(Some((_, size))) = reader.file_meta_nanos(&rel_path) {
            if size > note_limit_bytes {
                skipped.push(oversized_skip(rel_str.into_owned(), size, note_limit_bytes));
                continue;
            }
            if let Some(near) = maybe_near_limit(&rel_str, size, note_limit_bytes) {
                notes_near_size_limit.push(near);
            }
        }

        scanned_notes.push(ScannedNote { rel_path });
        scan_pb.set_message(format!("Scanning notes... {}", scanned_notes.len()));
        scan_pb.tick();
    }

    scan_pb.finish_with_message(format!("Scanned {} notes", scanned_notes.len()));

    // ── Phase 2: Parse markdown ───────────────────────────────────────────
    let total_notes = scanned_notes.len() as u64;
    let parse_pb = ProgressBar::new(total_notes);
    parse_pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.cyan} Parsing [{bar:30.cyan/dim}] {pos}/{len} {wide_msg}",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("━╸─"),
    );

    // We accumulate every node's data into batches plus a per-note context
    // so pass 2 (wikilink + tag resolution) can do its work without
    // re-parsing or re-walking.

    // Per-note parsing result, collected in parallel then merged sequentially.
    struct NoteParseOutcome {
        note: Note,
        headings: Vec<Heading>,
        sections: Vec<Section>,
        vault_note_edge: (String, String),
        note_heading_edges: Vec<(String, String)>,
        note_section_edges: Vec<(String, String)>,
        heading_section_edges: Vec<(String, String)>,
        heading_parent_edges: Vec<(String, String)>,
        note_context: NoteContext,
        /// nw-585: indexed, but without its unparsable frontmatter.
        frontmatter_unparsed: Option<SkippedFile>,
        utf8_lossy: Option<bool>,
    }

    #[allow(clippy::large_enum_variant)]
    enum NoteOutcome {
        Parsed(NoteParseOutcome),
        Skipped(SkippedFile),
    }

    // Run parsing in parallel — each note is independent: read, hash,
    // parse markdown, derive UIDs. CPU/IO-bound work that benefits from
    // multi-core execution.
    use rayon::prelude::*;

    // Same rolling-window CPU budget as the code-parse phase (see
    // `cpu_throttle`). Parse runs before the write gate is taken, so any
    // wait here never blocks other writers.
    let cpu_throttle = crate::cpu_throttle::CpuThrottle::global();

    let parse_one = |scanned: &ScannedNote| -> NoteOutcome {
        // nw-977: a throttle wait ends as soon as the request is cancelled,
        // and a cancelled request skips the read and parse of every note it
        // has not reached; the run is refused after the parse barrier below.
        cpu_throttle.check_with_cancel(cancel);
        let rel_path = scanned.rel_path.to_string_lossy().into_owned();
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            parse_pb.inc(1);
            return NoteOutcome::Skipped(SkippedFile::new(
                rel_path,
                SkipReasonCode::Cancelled,
                "index cancelled",
            ));
        }

        // Read via ContentReader.
        let (source, utf8_lossy) = match reader.read_file_with_utf8_quality(&scanned.rel_path) {
            Ok(s) => s,
            Err(err) => {
                parse_pb.inc(1);
                // nw-355/nw-469: oversize and binary are policy skips.
                return NoteOutcome::Skipped(note_read_failure_skip(
                    rel_path,
                    &err,
                    note_limit_bytes,
                ));
            }
        };
        // `file_meta_nanos` is unavailable for bare Git readers. Enforce the note
        // policy again on the returned content so any reader implementation
        // remains policy-correct even when it cannot preflight metadata.
        if source.len() as u64 > note_limit_bytes {
            parse_pb.inc(1);
            return NoteOutcome::Skipped(oversized_skip(
                rel_path,
                source.len() as u64,
                note_limit_bytes,
            ));
        }

        let parsed: ParsedNote = match parse_markdown(&rel_path, &source) {
            Ok(p) => p,
            Err(err) => {
                parse_pb.inc(1);
                return NoteOutcome::Skipped(SkippedFile::new(
                    rel_path.clone(),
                    SkipReasonCode::ParseError,
                    err.to_string(),
                ));
            }
        };

        let frontmatter_unparsed = frontmatter_unparsed_row(&rel_path, &parsed);

        let n_uid = note_uid(&v_uid, &rel_path);
        let frontmatter_json = if parsed
            .frontmatter
            .as_object()
            .is_some_and(|m| !m.is_empty())
        {
            serde_json::to_string(&parsed.frontmatter).ok()
        } else {
            None
        };

        // File timestamps — best-effort, never fatal. Uses direct
        // fs::metadata for created_at (not in ContentReader trait).
        let (created_at, modified_at) = match std::fs::metadata(vault_root.join(&scanned.rel_path))
        {
            Ok(meta) => {
                let created = meta.created().ok().and_then(format_system_time);
                let modified = meta.modified().ok().and_then(format_modified_system_time);
                (created, modified)
            }
            Err(_) => (None, None),
        };

        let note = Note {
            uid: n_uid.clone(),
            vault_uid: v_uid.clone(),
            file_path: rel_path.clone(),
            title: parsed.title.clone(),
            note_kind: parsed.note_kind,
            word_count: parsed.word_count,
            content_hash: parsed.content_hash.clone(),
            frontmatter: frontmatter_json,
            frontmatter_raw: parsed.frontmatter_raw.clone(),
            created_at,
            modified_at,
            pagerank_score: None,
            embedding: None,
        };
        let vault_note_edge = (v_uid.clone(), n_uid.clone());

        // Derive Heading UIDs and Heading nodes from the parsed outline.
        let heading_uids: Vec<String> = parsed
            .headings
            .iter()
            .map(|h| heading_uid(&n_uid, &h.slug, h.start_line))
            .collect();
        let mut headings = Vec::with_capacity(parsed.headings.len());
        let mut n_h_edges = Vec::with_capacity(parsed.headings.len());
        for (idx, h) in parsed.headings.iter().enumerate() {
            let h_uid = heading_uids[idx].clone();
            headings.push(Heading {
                uid: h_uid.clone(),
                note_uid: n_uid.clone(),
                level: h.level,
                text: h.text.clone(),
                slug: h.slug.clone(),
                start_line: h.start_line,
                end_line: h.end_line,
                content_hash: crate::hash::blake3_hex_short(&h.text),
                embedding: None,
            });
            n_h_edges.push((n_uid.clone(), h_uid));
        }

        // Heading parent edges: for each heading, find its nearest preceding
        // ancestor — the most recent heading whose level is strictly shallower.
        let mut h_parent_edges = Vec::new();
        for (idx, h) in parsed.headings.iter().enumerate() {
            for prev_idx in (0..idx).rev() {
                if parsed.headings[prev_idx].level < h.level {
                    h_parent_edges
                        .push((heading_uids[idx].clone(), heading_uids[prev_idx].clone()));
                    break;
                }
            }
        }

        // Derive Section UIDs and Section nodes.
        let mut sections = Vec::with_capacity(parsed.sections.len());
        let mut n_s_edges = Vec::with_capacity(parsed.sections.len());
        let mut h_s_edges = Vec::new();
        let mut section_uids: Vec<String> = Vec::with_capacity(parsed.sections.len());
        for sec in &parsed.sections {
            let text_hash = crate::hash::blake3_hex(&sec.text);
            let short = &text_hash[..12];
            let s_uid = section_uid(&n_uid, sec.start_line, short);
            let word_count = u32::try_from(sec.text.split_whitespace().count()).unwrap_or(u32::MAX);
            let heading_link = sec.heading_idx.map(|i| heading_uids[i].clone());
            sections.push(Section {
                uid: s_uid.clone(),
                note_uid: n_uid.clone(),
                heading_uid: heading_link.clone(),
                start_line: sec.start_line,
                end_line: sec.end_line,
                text_hash,
                text_content: sec.text.clone(),
                word_count,
                pagerank_score: None,
            });
            n_s_edges.push((n_uid.clone(), s_uid.clone()));
            if let Some(h_uid) = heading_link {
                h_s_edges.push((h_uid, s_uid.clone()));
            }
            section_uids.push(s_uid);
        }

        // Record per-note context for pass-2 cross-reference resolution.
        let folder = Path::new(&rel_path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let section_heading_text: Vec<Option<String>> = parsed
            .sections
            .iter()
            .map(|sec| {
                sec.heading_idx
                    .and_then(|i| parsed.headings.get(i))
                    .map(|h| h.text.to_lowercase())
            })
            .collect();

        let note_context = NoteContext {
            note_uid: n_uid,
            rel_path,
            title: parsed.title.clone(),
            folder,
            aliases: parsed.aliases.clone(),
            heading_uids,
            heading_slugs: parsed.headings.iter().map(|h| h.slug.clone()).collect(),
            heading_levels: parsed.headings.iter().map(|h| h.level).collect(),
            heading_texts: parsed.headings.iter().map(|h| h.text.clone()).collect(),
            section_uids,
            wikilinks: parsed.wikilinks.clone(),
            tags: parsed.tags.clone(),
            frontmatter: parsed.frontmatter.clone(),
            section_heading_text,
            block_ids: Some(note_block_ids(&parsed)),
        };

        parse_pb.inc(1);

        NoteOutcome::Parsed(NoteParseOutcome {
            note,
            headings,
            sections,
            vault_note_edge,
            note_heading_edges: n_h_edges,
            note_section_edges: n_s_edges,
            heading_section_edges: h_s_edges,
            heading_parent_edges: h_parent_edges,
            note_context,
            frontmatter_unparsed,
            utf8_lossy,
        })
    };

    // Same dedicated low-priority pool as the code-parse phase (index.rs).
    let outcomes: Vec<NoteOutcome> =
        crate::parse_pool::install_parse_pool(|| scanned_notes.par_iter().map(parse_one).collect());

    parse_pb.finish_and_clear();
    // nw-977: the flag only ever goes from unset to set, so a note skipped as
    // cancelled above implies it is set here, and a partial parse can never
    // reach the write.
    ensure_not_cancelled(cancel)?;

    // ── Sequential merge of parallel results ────────────────────────────
    let mut all_notes: Vec<Note> = Vec::new();
    let mut all_headings: Vec<Heading> = Vec::new();
    let mut all_sections: Vec<Section> = Vec::new();
    let mut edge_pairs: Vec<(String, String)> = Vec::new();
    let mut note_heading_edges: Vec<(String, String)> = Vec::new();
    let mut note_section_edges: Vec<(String, String)> = Vec::new();
    let mut heading_section_edges: Vec<(String, String)> = Vec::new();
    let mut heading_parent_edges: Vec<(String, String)> = Vec::new();
    let mut note_contexts: Vec<NoteContext> = Vec::new();
    let mut frontmatter_unparsed: Vec<SkippedFile> = Vec::new();
    let mut utf8_quality = Vec::new();

    for outcome in outcomes {
        match outcome {
            NoteOutcome::Skipped(sf) => {
                skipped.push(sf);
            }
            NoteOutcome::Parsed(p) => {
                utf8_quality.push((p.note.file_path.clone(), p.utf8_lossy));
                all_notes.push(p.note);
                all_headings.extend(p.headings);
                all_sections.extend(p.sections);
                edge_pairs.push(p.vault_note_edge);
                note_heading_edges.extend(p.note_heading_edges);
                note_section_edges.extend(p.note_section_edges);
                heading_section_edges.extend(p.heading_section_edges);
                heading_parent_edges.extend(p.heading_parent_edges);
                note_contexts.push(p.note_context);
                frontmatter_unparsed.extend(p.frontmatter_unparsed);
            }
        }
    }

    let notes_count = all_notes.len();
    let headings_count = all_headings.len();
    let sections_count = all_sections.len();
    tracing::info!(
        total_notes = notes_count,
        headings = headings_count,
        sections = sections_count,
        "vault indexing complete"
    );

    // ── Pass 2: cross-reference resolution (tags + wikilinks) ───────────────
    // All data is computed from in-memory `note_contexts` (WikilinkLookup does
    // not query the store), so we can pre-compute everything before touching
    // the DB and then flush it all in one transaction via `bulk_vault_write`.
    let resolve_pb = ProgressBar::new_spinner();
    resolve_pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    resolve_pb.set_message("Resolving wikilinks and tags...");
    resolve_pb.enable_steady_tick(std::time::Duration::from_millis(100));

    let mut all_tags: Vec<Tag> = Vec::new();
    let mut note_tag_edges: Vec<(String, String)> = Vec::new();
    let mut section_tag_edges: Vec<(String, String)> = Vec::new();
    let mut tag_uid_by_name: HashMap<String, String> = HashMap::new();

    for ctx in &note_contexts {
        for raw in &ctx.tags {
            let canonical = raw.name.to_lowercase();
            let t_uid = tag_uid_by_name
                .entry(canonical.clone())
                .or_insert_with(|| {
                    let uid = tag_uid(&v_uid, &canonical);
                    all_tags.push(Tag {
                        uid: uid.clone(),
                        vault_uid: v_uid.clone(),
                        name: canonical.clone(),
                    });
                    uid
                })
                .clone();
            match (raw.source, raw.section_idx) {
                (TagSource::Frontmatter, _) => {
                    note_tag_edges.push((ctx.note_uid.clone(), t_uid));
                }
                (TagSource::Inline, Some(sec_idx)) if sec_idx < ctx.section_uids.len() => {
                    section_tag_edges.push((ctx.section_uids[sec_idx].clone(), t_uid));
                }
                _ => {
                    // Inline tag with no resolvable section — treat as note-level.
                    note_tag_edges.push((ctx.note_uid.clone(), t_uid));
                }
            }
        }
    }
    let tags_count = all_tags.len();

    // ── Gated write region (nw-006) ───────────────────────────────────────
    // Everything above (scan + parse + in-memory tag/wikilink resolution) is
    // read-only with respect to the store, so it ran off the caller's write
    // gate. Acquire the gate now and hold it through the final commit. The
    // gate closure also performs the job-cancellation check in server mode, so
    // a cancelled job returns here after the off-lock parse — matching the code
    // path's behaviour exactly.
    //
    // nw-812: the write region is not CPU-throttled, so leave it headroom in
    // the process-wide window first — before, never under, the gate.
    ensure_not_cancelled(cancel)?;
    let _write_reservation =
        crate::cpu_throttle::CpuThrottle::global().reserve_write_headroom(cancel);
    // nw-977: last point at which a cancel is honoured. Nothing is held but
    // the reserve claim, which `_write_reservation` releases on this return.
    ensure_not_cancelled(cancel)?;
    let _write_guard = acquire_write_guard()?;
    let Some(publication_lease) = store.try_acquire_index_publication_lease()? else {
        // A watcher may own publication while needing this gate for its next
        // note. Yield BOTH authorities, then rescan: disk and graph snapshots
        // collected above are no longer authoritative after another writer.
        drop(_write_guard);
        drop(_write_reservation);
        // nw-1018: a cancel must end the wait, not outlast the owner.
        if !store.wait_until_index_publication_unowned_or(&|| cancel_requested(cancel)) {
            return Err(VaultIndexCancelled.into());
        }
        return rescan_after_concurrent_writer(
            "index publication was owned by another writer",
            reader,
            store,
            instance_id,
            vault_name,
            ignore_set,
            record_repo_sha,
            cancel,
            acquire_write_guard,
            attempt,
            snapshot_generation,
        );
    };

    if store.graph_generation() != snapshot_generation
        || store.index_publication_revision() != snapshot_publication_revision.wrapping_add(1)
    {
        drop(publication_lease);
        drop(_write_guard);
        drop(_write_reservation);
        return rescan_after_concurrent_writer(
            "the graph advanced between the scan and the gated write",
            reader,
            store,
            instance_id,
            vault_name,
            ignore_set,
            record_repo_sha,
            cancel,
            acquire_write_guard,
            attempt,
            snapshot_generation,
        );
    }

    // Whether this vault was already indexed. If so, the atomic reindex write
    // below cascade-deletes the old data and re-inserts the new data in a
    // SINGLE transaction (via `bulk_vault_reindex_write`), so concurrent
    // readers only ever observe the complete old vault or the complete new
    // vault — never the empty intermediate that a separate delete transaction
    // used to expose. Tag nodes are (re-)inserted inside that same transaction;
    // the cascade delete removes this vault's old tags first, so no duplicate
    // handling is needed (tags are vault-scoped by uid). Captured under the
    // gate, before the write.
    let vault_existed = store.lookup_vault(&v_uid).is_ok();

    // nw-287: refuse a whole-vault deletion that was INFERRED rather than
    // observed. `bulk_vault_reindex_write` is a total replacement — it
    // cascade-deletes the old vault and inserts the scan's result — so an empty
    // scan over a vault that HELD notes commits as "every note was deleted".
    //
    // `FilesystemReader::list_files` now refuses an unreadable root, which
    // closes the reported case. This guard is the belt: an unmounted volume
    // presents as an empty-but-READABLE directory, which no enumeration check
    // can distinguish from a genuinely emptied vault. The destructive reading
    // must not be the default one, and the watcher route has no human reading
    // the exit code.
    if all_notes.is_empty() && vault_existed {
        // The guard turns on "are there notes indexed?", so it can only be
        // trusted if the answer is COMPLETE. nw-335 made this scan skip a row
        // it cannot decode and disclose it in a log line, so a vault whose rows
        // are all undecodable reads as "nothing indexed" — the guard stands
        // down and the reindex deletes the vault it could not read. A count
        // that could not be taken in full is not a count of zero, and this is
        // the one place where reading it as zero is destructive.
        let (existing, integrity) = store
            .list_notes_with_integrity(Some(&v_uid))
            .context("count indexed notes before the stale-drop")?;
        // An explicit policy exclusion is observed inventory evidence, unlike
        // an empty mount or failed walk. Permit an empty replacement only
        // when this scan positively accounted for every incumbent as ignored.
        let all_observed_ignored = !existing.is_empty()
            && existing.iter().all(|note| {
                skipped.iter().any(|skip| {
                    skip.path == note.file_path
                        && skip.reason_code == SkipReasonCode::Ignored
                        && skip.reason == BRAINIGNORE_SKIP_REASON
                })
            });
        if !existing.is_empty() && !all_observed_ignored {
            anyhow::bail!(
                "refusing to reindex vault '{vault_name}' at {root_str}: the scan found no \
                 note files, but {} note(s) are indexed. Committing this would delete every \
                 one of them. Check that the vault directory is readable and mounted; if it \
                 really is empty, drop it with `nestweaver brain remove`.",
                existing.len()
            );
        }
        if let Some(disclosure) = integrity.disclosure() {
            anyhow::bail!(
                "refusing to reindex vault '{vault_name}' at {root_str}: the scan found no \
                 note files, and the indexed note count could not be read in full, so \
                 \"nothing is indexed\" is NOT established -- {disclosure} Committing this \
                 could delete notes this process was unable to see. Check that the vault \
                 directory is readable and mounted. If its notes really are gone, drop and \
                 re-add the vault (`nestweaver brain remove <vault>`, then `nestweaver brain \
                 add <vault>`), or restore a backup with `nestweaver backup restore <archive> \
                 --data-dir <dir>`."
            );
        }
    }

    // Wikilink resolution: build lookup indices once, then 5-priority match.
    let lookup = WikilinkLookup::build(&note_contexts, Some(vault_root));

    // nw-122: (section, target_node, confidence, display_text, link_target).
    let mut wikilink_to_note: Vec<(String, String, f32, String, String)> = Vec::new();
    let mut wikilink_to_heading: Vec<(String, String, f32, String, String)> = Vec::new();
    let mut wikilinks_unresolved: usize = 0;
    // (uid, source_note_uid, source_path, source_title, wikilink_text)
    let mut unresolved_records: Vec<(String, String, String, String, String)> = Vec::new();

    for ctx in &note_contexts {
        for wl in &ctx.wikilinks {
            let raw_target = wikilink_target_text(wl);
            // Pass the source section's UID (where the link appears).
            //
            // nw-344: this was a bare `continue`. A link taken by it produced no
            // WIKILINK_TO_NOTE edge, no UnresolvedWikilink node and no increment
            // to either counter — invisible on BOTH surfaces at once, which is a
            // health tool reporting nothing wrong because it never saw the link.
            // Record it as unresolved instead. `UnresolvedWikilink` is keyed on
            // the source NOTE, not the section, so a note-scoped uid is enough,
            // and LINK COUNT IN == EDGES OUT PLUS BROKEN ROWS becomes structural
            // rather than a property of whichever fixture happens to be on hand.
            let Some(source_section_uid) = ctx.section_uids.get(wl.section_idx) else {
                tracing::warn!(
                    "wikilink '{}' in '{}' names section {} of {}; recording it as \
                     unresolved rather than dropping it silently",
                    wl.target,
                    ctx.rel_path,
                    wl.section_idx,
                    ctx.section_uids.len(),
                );
                wikilinks_unresolved += 1;
                unresolved_records.push((
                    format!(
                        "unresolved:{}:{}",
                        ctx.note_uid,
                        crate::hash::blake3_hex_short(&raw_target)
                    ),
                    ctx.note_uid.clone(),
                    ctx.rel_path.clone(),
                    ctx.title.clone(),
                    raw_target.clone(),
                ));
                continue;
            };
            let display = wl.display.clone().unwrap_or_else(|| raw_target.clone());

            let resolved = lookup.resolve_wikilink(wl, &ctx.folder);
            if resolved.unresolved {
                wikilinks_unresolved += 1;
                unresolved_records.push((
                    format!(
                        "unresolved:{}:{}",
                        source_section_uid,
                        crate::hash::blake3_hex_short(&raw_target)
                    ),
                    ctx.note_uid.clone(),
                    ctx.rel_path.clone(),
                    ctx.title.clone(),
                    raw_target.clone(),
                ));
            }
            for (target, confidence, heading) in resolved.targets {
                let edge = (
                    source_section_uid.clone(),
                    target,
                    confidence,
                    display.clone(),
                    raw_target.clone(),
                );
                if heading {
                    wikilink_to_heading.push(edge);
                } else {
                    wikilink_to_note.push(edge);
                }
            }
        }
    }

    let resolved_link_edges = wikilink_to_note.len() + wikilink_to_heading.len();
    // nw-345: report every population the run produces, so no consumer has to
    // infer one from another. `unresolved_records` holds one entry per
    // OCCURRENCE; its uid is the (section, target) key the graph dedupes on,
    // and (note, target) is what `broken_wikilinks` collapses to downstream.
    let unresolved_link_section_targets = unresolved_records
        .iter()
        .map(|record| record.0.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();
    let unresolved_link_targets = unresolved_records
        .iter()
        .map(|record| (record.1.as_str(), record.4.as_str()))
        .collect::<std::collections::HashSet<_>>()
        .len();

    // 3 & 4. Flush all nodes and edges for this vault in one transaction.
    // The durable dirty marker is established immediately before the first
    // possible graph write and remains until generation/artifact publication
    // has completed.
    // Before the dirty marker and the graph write: a death from here until
    // the commit below must stay visible after the restart.
    record_vault_index_interrupted(store.db_path(), vault_root);
    let graph_publication = crate::manifest::begin_graph_mutation_publication_on_lease(
        store,
        publication_lease,
        "full vault refresh".into(),
        None,
        false,
    )?;
    let notes_deleted = {
        let vault_note_refs: Vec<(&str, &str)> = edge_pairs
            .iter()
            .map(|(v, n)| (v.as_str(), n.as_str()))
            .collect();
        let note_heading_refs: Vec<(&str, &str)> = note_heading_edges
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let note_section_refs: Vec<(&str, &str)> = note_section_edges
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let heading_section_refs: Vec<(&str, &str)> = heading_section_edges
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let heading_parent_refs: Vec<(&str, &str)> = heading_parent_edges
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let note_tag_refs: Vec<(&str, &str)> = note_tag_edges
            .iter()
            .map(|(n, t)| (n.as_str(), t.as_str()))
            .collect();
        let section_tag_refs: Vec<(&str, &str)> = section_tag_edges
            .iter()
            .map(|(s, t)| (s.as_str(), t.as_str()))
            .collect();
        let wl_note_refs: Vec<(&str, &str, f32, &str, &str)> = wikilink_to_note
            .iter()
            .map(|(s, n, c, d, t)| (s.as_str(), n.as_str(), *c, d.as_str(), t.as_str()))
            .collect();
        let wl_head_refs: Vec<(&str, &str, f32, &str, &str)> = wikilink_to_heading
            .iter()
            .map(|(s, h, c, d, t)| (s.as_str(), h.as_str(), *c, d.as_str(), t.as_str()))
            .collect();

        store
            .bulk_vault_reindex_write_with_strategy(
                &Vault {
                    uid: v_uid.clone(),
                    name: vault_name.to_string(),
                    root_path: root_str.clone(),
                    instance_id: instance_id.to_string(),
                },
                vault_existed,
                &all_notes,
                &all_headings,
                &all_sections,
                &vault_note_refs,
                &note_heading_refs,
                &note_section_refs,
                &heading_section_refs,
                &heading_parent_refs,
                &all_tags,
                &note_tag_refs,
                &section_tag_refs,
                &wl_note_refs,
                &wl_head_refs,
                reader.strategy_replacement(),
            )
            .context("bulk_vault_reindex_write")?
    };

    // Persist genuinely-unresolved wikilinks so broken-links surfaces them.
    // Dedup by uid first (many identical `[[missing]]` links in one section share
    // a uid), then batch-insert on a single connection — a per-row insert here
    // opened a fresh connection per link and made a note with thousands of
    // unresolved links take tens of seconds to a hang.
    {
        let mut seen = std::collections::HashSet::new();
        unresolved_records.retain(|(uid, ..)| seen.insert(uid.clone()));
        if let Err(e) = store.batch_insert_unresolved_wikilinks(&unresolved_records) {
            tracing::warn!("failed to record unresolved wikilinks: {e}");
        }
    }

    resolve_pb.finish_and_clear();

    // ── Pass 3: F11 typed Note→Note relationships ──────────────────────────
    // Derive Supersedes / DependsOn / CausedBy / RelatesTo edges from
    // frontmatter keys and heading-grouped wikilinks. Generic ungrouped
    // wikilinks are untouched (no regression on WIKILINK edges).
    let typed_edges = derive_typed_edges(&note_contexts, &lookup);
    if !typed_edges.is_empty()
        && let Err(e) = store.batch_insert_edges(&typed_edges)
    {
        tracing::warn!("failed to insert typed relationship edges: {e}");
    }

    // nw-003: record the indexed SHA on the repo's Repo node (server-mode vault
    // path only). The markdown indexer above only writes Note/Section/Heading
    // nodes and never touches the Repo row, so without this the row keeps an
    // empty indexed_sha and the worker's up-to-date short-circuit never fires —
    // re-indexing the whole vault every poll. `vault_name` is the repo URL in
    // this path; recorded under the same write gate as the vault commit.
    if let Some(sha) = record_repo_sha.filter(|_| reader.strategy_replacement().is_none()) {
        record_repo_indexed_sha(store, instance_id, vault_name, sha)?;
    }

    let publication = graph_publication.finish(true)?;
    clear_vault_index_interrupted(store.db_path(), vault_root);
    // nw-587: evidence that survives losing the graph's un-checkpointed tail.
    // Local-directory vaults only: the server-mode path (`record_repo_sha`)
    // indexes a repo checkout under its URL, which `brain add` cannot re-add.
    if record_repo_sha.is_none() {
        crate::vault_registration::record_for_store(
            store,
            &Vault {
                uid: v_uid.clone(),
                name: vault_name.to_string(),
                root_path: root_str.clone(),
                instance_id: instance_id.to_string(),
            },
        );
    }

    // ── Summary ───────────────────────────────────────────────────────────
    let elapsed = started.elapsed();
    eprintln!(
        "Done: {} notes, {} headings, {} sections, {} tags, \
         {} wikilink edges ({:.1}s)",
        notes_count,
        headings_count,
        sections_count,
        tags_count,
        resolved_link_edges,
        elapsed.as_secs_f64(),
    );

    persist_skipped_notes_replace(
        store.db_path(),
        vault_root,
        &skipped,
        &notes_near_size_limit,
        &frontmatter_unparsed,
    );
    crate::lossy_notes::update(
        store,
        vault_root,
        &utf8_quality,
        &[],
        true,
        publication.generation_after,
    )
    .context("vault graph committed but decode-quality disclosure could not be persisted")?;

    let mut invalid_utf8_notes: Vec<_> = utf8_quality
        .iter()
        .filter_map(|(path, quality)| (*quality == Some(true)).then_some(path.clone()))
        .collect();
    invalid_utf8_notes.sort();
    Ok(MarkdownRefreshResult {
        index: MarkdownIndexResult {
            vault_uid: v_uid,
            vault_name: vault_name.to_string(),
            notes_count,
            headings_count,
            sections_count,
            tags_count,
            resolved_link_edges,
            unresolved_link_occurrences: wikilinks_unresolved,
            unresolved_link_section_targets,
            unresolved_link_targets,
            skipped,
            frontmatter_unparsed,
        },
        notes_deleted,
        publication,
        notes_near_size_limit,
        invalid_utf8_notes,
        utf8_quality_complete: utf8_quality.iter().all(|(_, quality)| quality.is_some()),
    })
}

// ── Pass-2 support: wikilink resolution ────────────────────────────────────

/// Per-note context accumulated during pass 1 for use in pass 2.
struct NoteContext {
    note_uid: String,
    rel_path: String,
    title: String,
    folder: String,
    aliases: Vec<String>,
    heading_uids: Vec<String>,
    heading_slugs: Vec<String>,
    /// Heading levels (1-6), parallel to `heading_uids` and `heading_slugs`.
    heading_levels: Vec<u8>,
    /// Heading text, parallel to `heading_uids`; anchors match by its slug.
    heading_texts: Vec<String>,
    section_uids: Vec<String>,
    wikilinks: Vec<RawWikilink>,
    tags: Vec<RawTag>,
    /// Parsed frontmatter (F11: source of `supersedes:`/`depends_on:` etc.).
    frontmatter: serde_json::Value,
    /// Lowercased heading text for each section index (F11: detects
    /// "Supersedes" / "Depends on" / "See also" groups). `None` for the
    /// preamble or a section with no owning heading.
    section_heading_text: Vec<Option<String>>,
    /// Lowercased Obsidian block ids (`^blk1`) declared in the note, or `None`
    /// when they are not known: a note loaded from the store keeps no block
    /// ids, so a block link into it cannot be checked and resolves to the note.
    block_ids: Option<HashSet<String>>,
}

/// Lowercased block ids of a parsed note, for block-reference links.
fn note_block_ids(parsed: &nestweaver_parser::markdown::ParsedNote) -> HashSet<String> {
    parsed
        .block_refs
        .iter()
        .map(|(_, id)| id.to_lowercase())
        .collect()
}

/// A navigable destination resolved by the indexing wikilink policy.
#[derive(Debug, serde::Serialize)]
pub struct WikilinkDestination {
    pub note_uid: String,
    pub heading_uid: Option<String>,
    pub heading_slug: Option<String>,
}

/// Resolve a UI reference using only the originating vault's metadata.
/// Navigation requires a single canonical destination; indexing may retain
/// multiple low-confidence edges, but a browser must never choose one for users.
pub fn resolve_note_wikilink(
    source: &Note,
    notes: &[Note],
    headings: &[Heading],
    target: &str,
    vault_root: &Path,
) -> Result<WikilinkDestination, &'static str> {
    let mut headings_by_note: HashMap<&str, Vec<&Heading>> = HashMap::new();
    for heading in headings {
        headings_by_note
            .entry(heading.note_uid.as_str())
            .or_default()
            .push(heading);
    }
    // Stored headings come back in scan order; anchors need document order.
    for local in headings_by_note.values_mut() {
        local.sort_by(|a, b| (a.start_line, &a.uid).cmp(&(b.start_line, &b.uid)));
    }
    let contexts: Vec<NoteContext> = notes
        .iter()
        .filter(|note| note.vault_uid == source.vault_uid)
        .map(|note| {
            let frontmatter: serde_json::Value = note
                .frontmatter
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            let aliases = match frontmatter
                .get("aliases")
                .or_else(|| frontmatter.get("alias"))
            {
                Some(serde_json::Value::Array(values)) => values
                    .iter()
                    .filter_map(|value| {
                        value
                            .as_str()
                            .map(str::trim)
                            .filter(|alias| !alias.is_empty())
                            .map(str::to_string)
                    })
                    .collect(),
                Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
                    vec![value.trim().to_string()]
                }
                _ => Vec::new(),
            };
            let local_headings = headings_by_note
                .get(note.uid.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let path = note.file_path.replace('\\', "/");
            NoteContext {
                note_uid: note.uid.clone(),
                rel_path: path.clone(),
                title: note.title.clone(),
                folder: path
                    .rsplit_once('/')
                    .map_or("", |(folder, _)| folder)
                    .to_string(),
                aliases,
                heading_uids: local_headings
                    .iter()
                    .map(|heading| heading.uid.clone())
                    .collect(),
                heading_slugs: local_headings
                    .iter()
                    .map(|heading| heading.slug.clone())
                    .collect(),
                heading_levels: local_headings.iter().map(|heading| heading.level).collect(),
                heading_texts: local_headings
                    .iter()
                    .map(|heading| heading.text.clone())
                    .collect(),
                section_uids: Vec::new(),
                wikilinks: Vec::new(),
                tags: Vec::new(),
                frontmatter,
                section_heading_text: Vec::new(),
                block_ids: None,
            }
        })
        .collect();
    let lookup = WikilinkLookup::build(&contexts, Some(vault_root));
    let (note_target, anchor) = target
        .split_once('#')
        .map_or((target, None), |(note, heading)| (note, Some(heading)));
    let source_path = source.file_path.replace('\\', "/");
    let folder = source_path
        .rsplit_once('/')
        .map_or("", |(folder, _)| folder);
    let note_target = if note_target.trim().is_empty() {
        source_path.as_str()
    } else {
        note_target.trim()
    };
    // Explicit cross-vault prefixes are outside this origin-scoped web route.
    if note_target
        .find(':')
        .is_some_and(|colon| colon > 1 && colon < note_target.find('/').unwrap_or(usize::MAX))
    {
        return Err("wikilink_unresolved");
    }
    let ResolveOutcome::Resolved(candidates) = lookup.resolve(note_target, folder) else {
        return Err("wikilink_unresolved");
    };
    if candidates.len() != 1 {
        return Err("wikilink_ambiguous");
    }
    let resolved = lookup.resolve_wikilink(
        &RawWikilink {
            markdown_url: false,
            target: note_target.to_string(),
            heading_anchor: anchor.map(str::to_string),
            display: None,
            transclude: false,
            section_idx: 0,
            line: 0,
            vault_prefix: None,
        },
        folder,
    );
    if resolved.unresolved || resolved.targets.is_empty() {
        return Err(if anchor.is_some() {
            "wikilink_heading_missing"
        } else {
            "wikilink_unresolved"
        });
    }
    let heading_uid = resolved
        .targets
        .first()
        .filter(|target| target.2)
        .map(|target| target.0.clone());
    let heading_slug = heading_uid
        .as_ref()
        .and_then(|uid| headings.iter().find(|heading| &heading.uid == uid))
        .map(|heading| heading.slug.clone());
    Ok(WikilinkDestination {
        note_uid: candidates[0].note_uid.clone(),
        heading_uid,
        heading_slug,
    })
}

/// Candidate target of a wikilink resolution. Carries the priority-tier
/// confidence so the caller can split it across ambiguous candidates.
#[derive(Debug, Clone)]
struct ResolveCandidate {
    note_uid: String,
    confidence: f32,
}

#[derive(Debug)]
enum ResolveOutcome {
    Resolved(Vec<ResolveCandidate>),
    Unresolved,
}

/// Lookup indices built once over all notes in the vault. Drives the
/// 5-priority wikilink resolver.
/// Resolve `.`/`..` segments in a vault-relative link against the folder the
/// link was written in. Returns `None` if the path escapes the vault root
/// (nw-165).
pub(crate) fn normalize_relative(source_folder: &str, key: &str) -> Option<String> {
    let mut parts: Vec<&str> = if source_folder.is_empty() {
        Vec::new()
    } else {
        source_folder.split('/').filter(|s| !s.is_empty()).collect()
    };
    for segment in key.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Rebase only paths proven to belong to the originating vault. Component
/// comparison prevents `/vault-other` prefix collisions; parent components and
/// non-native separators are refused rather than guessed or basename-matched.
fn normalize_absolute_target(target: &str, vault_root: Option<&Path>) -> Option<String> {
    use std::path::Component;
    let root = vault_root?;
    let path = Path::new(target);
    if !root.is_absolute() || !path.is_absolute() || target.contains('\\') {
        return None;
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    Some(relative.to_str()?.replace('\\', "/"))
}

/// Markdown link paths are URLs, unlike literal `[[wikilink]]` names. Decode
/// once, keeping the original RawWikilink target untouched for diagnostics.
/// Escaped separators, traversal and a second encoded layer are rejected.
fn normalize_markdown_target(
    target: &str,
    folder: &str,
    vault_root: Option<&Path>,
) -> Option<String> {
    let mut decoded = Vec::with_capacity(target.len());
    let bytes = target.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hi = (bytes.get(index + 1).copied()? as char).to_digit(16)?;
            let lo = (bytes.get(index + 2).copied()? as char).to_digit(16)?;
            let byte = (hi * 16 + lo) as u8;
            if matches!(byte, b'/' | b'\\' | b'%') || byte.is_ascii_control() {
                return None;
            }
            decoded.push(byte);
            index += 3;
        } else {
            if bytes[index].is_ascii_control() || bytes[index] == b'\\' {
                return None;
            }
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    if decoded
        .split('/')
        .zip(target.split('/'))
        .any(|(decoded_part, original)| {
            original.contains('%') && matches!(decoded_part, "." | "..")
        })
    {
        return None;
    }
    if decoded.contains("://") || decoded.starts_with("//") {
        return None;
    }
    if Path::new(&decoded).is_absolute() {
        normalize_absolute_target(&decoded, vault_root)
    } else {
        normalize_relative(folder, &decoded)
    }
}

/// Ordered exact identities for a Markdown URL. An explicit dot segment names
/// a path relative to the source, not a second independently rooted candidate.
/// Keep this policy shared by lookup and incremental dependency matching.
fn markdown_target_paths(
    target: &str,
    folder: &str,
    vault_root: Option<&Path>,
) -> [Option<String>; 2] {
    let source_path = normalize_markdown_target(target, folder, vault_root);
    if !Path::new(target).is_absolute() && target.split('/').any(|part| matches!(part, "." | ".."))
    {
        return [source_path, None];
    }
    let root_path = normalize_markdown_target(target, "", vault_root);
    if target.contains('/') {
        [root_path, source_path]
    } else {
        [source_path, root_path]
    }
}

/// Canonical comparison key; stored paths and titles retain their original spelling.
pub fn wikilink_lookup_key(value: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    value
        .trim()
        .replace('\\', "/")
        .to_lowercase()
        .nfc()
        .collect()
}

/// Split a vault-relative folder into lowercased path components.
///
/// Empty components are dropped so `""`, `"/"` and `"a//b"` normalise the way
/// callers expect, and the vault root becomes the empty prefix that is an
/// ancestor of every folder.
fn folder_components(folder: &str) -> Vec<String> {
    folder
        .replace('\\', "/")
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(wikilink_lookup_key)
        .collect()
}

/// Preserve fragment identity in diagnostics and persisted edge metadata.
/// The parser separates the note, vault prefix, and heading components.
fn wikilink_target_text(link: &RawWikilink) -> String {
    let mut target = match &link.vault_prefix {
        Some(vault) => format!("{vault}:{}", link.target),
        None => link.target.clone(),
    };
    if let Some(anchor) = &link.heading_anchor {
        target.push('#');
        target.push_str(anchor);
    }
    target
}

/// Relinking follows the note's identity even when the broken record names a
/// missing heading. Otherwise a heading restoration never revisits its source.
fn wikilink_note_target(target: &str) -> &str {
    let note = target.split_once('#').map_or(target, |(note, _)| note);
    // Match the parser's existing vault-prefix split. This restores the local
    // lookup key, not cross-vault routing: resolve_wikilink currently resolves
    // RawWikilink.target within this vault. Keep the prefix in raw diagnostics.
    let slash = note.find('/').unwrap_or(usize::MAX);
    if let Some(colon) = note.find(':')
        && colon > 1
        && colon < slash
    {
        &note[colon + 1..]
    } else {
        note
    }
}

fn wikilink_target_affected(
    raw_target: &str,
    source_path: &str,
    affected_names: &HashSet<String>,
    vault_root: Option<&Path>,
) -> bool {
    let target = wikilink_lookup_key(wikilink_note_target(raw_target));
    let source = wikilink_lookup_key(source_path);
    let folder = source.rsplit_once('/').map_or("", |(folder, _)| folder);
    // Join is insufficient for ../target: identities contain target, not
    // sub/../target. Use the same lexical normalization as note resolution.
    let relative = normalize_relative(folder, &target);
    // Persisted diagnostics intentionally keep original syntax. Conservatively
    // revisit both literal and URL identities; reparsing the source selects the
    // actual syntax before any edge is written.
    let url_targets = markdown_target_paths(wikilink_note_target(raw_target), folder, vault_root);
    affected_names.contains(&target)
        || url_targets
            .iter()
            .flatten()
            .any(|path| affected_names.contains(&wikilink_lookup_key(path)))
        || relative
            .as_ref()
            .is_some_and(|path| affected_names.contains(path))
        || affected_names
            .iter()
            .any(|identity| identity.ends_with(&format!("/{target}")))
}

struct ResolvedWikilink {
    /// (target UID, confidence, is heading). An anchor never becomes a note edge.
    targets: Vec<(String, f32, bool)>,
    /// One unresolved record per original reference, even if several candidate
    /// notes lack its heading. A missing note is not also a missing heading.
    unresolved: bool,
}

/// One heading of a note as the anchor resolver sees it.
struct LookupHeading<'a> {
    level: u8,
    /// Stored, de-duplicated slug.
    slug: &'a str,
    /// Slug of the heading text alone, before de-duplication. Empty when the
    /// text has no slug; such a heading is never a link target.
    base: String,
    /// The heading text itself contains `#`.
    has_hash: bool,
    uid: &'a str,
    /// Index of the nearest earlier heading with a smaller level, if any.
    parent: Option<usize>,
}

struct WikilinkLookup<'a> {
    /// Path key → note_uid. Path keys are lowercased, with optional ".md"
    /// stripped, normalised to forward slashes.
    by_path: HashMap<String, &'a str>,
    ambiguous_paths: HashSet<String>,
    vault_root: Option<PathBuf>,
    /// Lowercased title → list of note_uids that have that title.
    by_title: HashMap<String, Vec<&'a str>>,
    /// Lowercased alias → list of note_uids that declare that alias.
    by_alias: HashMap<String, Vec<&'a str>>,
    /// Lowercased filename stem → list of note_uids. Global lookup that
    /// mirrors Obsidian's shortest-path resolution.
    by_stem: HashMap<String, Vec<&'a str>>,
    /// note_uid → folder (relative, forward-slash). For same-folder priority.
    folder_by_note: HashMap<&'a str, &'a str>,
    /// note_uid → every heading in document order. For anchor resolution;
    /// headings whose text has no slug stay in the list (they are real
    /// ancestors) but are never matched.
    headings_by_note: HashMap<&'a str, Vec<LookupHeading<'a>>>,
    /// note_uid → its block ids, when known. For `[[Note#^block]]` links.
    blocks_by_note: HashMap<&'a str, &'a HashSet<String>>,
    /// (folder, lowercased filename stem) → note_uids in that folder.
    ///
    /// Stems ONLY. This map used to hold titles as well, under the same key
    /// space, which broke its own `len() == 1` uniqueness test two ways: a note
    /// whose title equalled its own stem pushed itself twice, and a folder
    /// holding one title-match plus one stem-match looked ambiguous when those
    /// are two different tiers by design (nw-290).
    by_folder_stem: HashMap<(String, String), Vec<&'a str>>,
    /// All known note UIDs (F11: lets frontmatter reference a canonical UID).
    known_uids: HashSet<&'a str>,
}

impl<'a> WikilinkLookup<'a> {
    fn build(notes: &'a [NoteContext], vault_root: Option<&Path>) -> Self {
        let mut by_path: HashMap<String, &'a str> = HashMap::new();
        let mut ambiguous_paths = HashSet::new();
        let mut by_title: HashMap<String, Vec<&'a str>> = HashMap::new();
        let mut by_alias: HashMap<String, Vec<&'a str>> = HashMap::new();
        let mut by_stem: HashMap<String, Vec<&'a str>> = HashMap::new();
        let mut folder_by_note: HashMap<&'a str, &'a str> = HashMap::new();
        let mut headings_by_note: HashMap<&'a str, Vec<LookupHeading<'a>>> = HashMap::new();
        let mut blocks_by_note: HashMap<&'a str, &'a HashSet<String>> = HashMap::new();
        let mut by_folder_stem: HashMap<(String, String), Vec<&'a str>> = HashMap::new();
        let mut known_uids: HashSet<&'a str> = HashSet::new();

        for note in notes {
            known_uids.insert(note.note_uid.as_str());
            // Path forms: "folder/note", "folder/note.md", normalised lowercase.
            let path_lc = wikilink_lookup_key(&note.rel_path);
            let mut insert_path = |key: String| {
                if by_path
                    .insert(key.clone(), note.note_uid.as_str())
                    .is_some_and(|previous| previous != note.note_uid)
                {
                    ambiguous_paths.insert(key);
                }
            };
            insert_path(path_lc.clone());
            if let Some(stripped) = path_lc.strip_suffix(".md") {
                insert_path(stripped.to_string());
            } else if let Some(stripped) = path_lc.strip_suffix(".markdown") {
                insert_path(stripped.to_string());
            }

            by_title
                .entry(wikilink_lookup_key(&note.title))
                .or_default()
                .push(note.note_uid.as_str());

            for alias in &note.aliases {
                by_alias
                    .entry(wikilink_lookup_key(alias))
                    .or_default()
                    .push(note.note_uid.as_str());
            }

            folder_by_note.insert(note.note_uid.as_str(), note.folder.as_str());

            // Index per-folder lookup keys: lowercased title AND lowercased
            // filename stem. Lets `[[my-note]]` resolve to `folder/my-note.md`
            // even when no other note shares that title globally.
            let folder = wikilink_lookup_key(&note.folder);
            if let Some(stem) = std::path::Path::new(&note.rel_path)
                .file_stem()
                .and_then(|s| s.to_str())
            {
                let stem_lc = wikilink_lookup_key(stem);
                by_folder_stem
                    .entry((folder, stem_lc.clone()))
                    .or_default()
                    .push(note.note_uid.as_str());
                by_stem
                    .entry(stem_lc)
                    .or_default()
                    .push(note.note_uid.as_str());
            }

            let heading_list: Vec<LookupHeading<'a>> = note
                .heading_slugs
                .iter()
                .zip(note.heading_uids.iter())
                .zip(note.heading_levels.iter())
                .zip(note.heading_texts.iter())
                .map(|(((slug, uid), level), text)| LookupHeading {
                    level: *level,
                    slug: slug.as_str(),
                    base: slugify_anchor(text),
                    has_hash: text.contains('#'),
                    uid: uid.as_str(),
                    parent: None,
                })
                .collect();
            let mut heading_list = heading_list;
            let mut open: Vec<usize> = Vec::new();
            for index in 0..heading_list.len() {
                let level = heading_list[index].level;
                while open
                    .last()
                    .is_some_and(|&top| heading_list[top].level >= level)
                {
                    open.pop();
                }
                heading_list[index].parent = open.last().copied();
                open.push(index);
            }
            headings_by_note.insert(note.note_uid.as_str(), heading_list);
            if let Some(blocks) = &note.block_ids {
                blocks_by_note.insert(note.note_uid.as_str(), blocks);
            }
        }

        Self {
            by_path,
            ambiguous_paths,
            vault_root: vault_root.map(Path::to_path_buf),
            by_title,
            by_alias,
            by_stem,
            folder_by_note,
            headings_by_note,
            blocks_by_note,
            by_folder_stem,
            known_uids,
        }
    }

    /// Apply the priority resolution scheme to `target`. Confidence decreases
    /// monotonically down the chain — an earlier (more authoritative) tier
    /// must never score below a later one, so downstream consumers can
    /// threshold on confidence without inverting the resolver's own ordering.
    ///
    /// ONE stated exception, and it is not a violation of the intent: priority
    /// 7 re-enters priorities 2-4 with the key's BASENAME (nw-343), so it can
    /// return 0.95/0.92/0.90 from a position below priority 5. The two ladders
    /// are DISJOINT by construction — priorities 2-4 key on the whole key and
    /// their maps can never hold a `/`, so they are a guaranteed miss for a
    /// path-qualified key, and priority 7 is guarded by `key.contains('/')`.
    /// Confidence therefore still reflects evidence strength: a basename that
    /// earns the same-folder tier earns it whether or not the author also wrote
    /// a path prefix. Do not "restore" monotonicity by capping the re-entry —
    /// that is the confidence inversion nw-343 exists to remove.
    ///
    /// **FILENAME BEFORE TITLE; DIRECTORY PROXIMITY BEFORE GLOBALITY.**
    ///
    /// - Priority 1: path match — target contains `/` and matches a known
    ///   path (lowercased, with/without `.md`) → 1.0.
    /// - Priority 2: same-folder filename stem → 0.95.
    /// - Priority 3: NEAREST-ANCESTOR filename stem → 0.92.
    /// - Priority 4: unique global filename stem (Obsidian shortest-path) → 0.90.
    /// - Priority 5: unique global title → 1.0 when NO file in the vault
    ///   carries that stem, otherwise 0.80.
    /// - Priority 6: alias match → unique 0.7, ambiguous split.
    /// - Priority 7: path-qualified fallback — re-enters priorities 2-4 with
    ///   the last path segment (0.95 / 0.92 / 0.90), then unique global title
    ///   on that segment → 0.85.
    /// - Priority 8: ambiguous title match → same-folder narrowing 0.5,
    ///   otherwise split across all candidates.
    ///
    /// There is deliberately NO same-folder TITLE tier. Placed above priority 5
    /// it made proximity DECREASE confidence — a title link to a sibling scored
    /// 0.85 while the identical link written from another folder scored 1.0 —
    /// and its only unique job, preferring a co-located note when a title is
    /// ambiguous vault-wide, is already priority 8's narrowing. Adding it would
    /// also push every same-folder title link into `broken_wikilinks`, which is
    /// the surface nw-297 exists to keep readable.
    ///
    /// The title tier used to sit at priority 2, ABOVE every filename tier, and
    /// return 1.0. One note that lost its `# ` heading therefore fell back to
    /// its bare stem as a title, became the unique global title match, and
    /// captured every unqualified `[[Name]]` in the vault — 12 of them across
    /// five unrelated workspaces — at exactly the confidence
    /// `GraphStore::broken_wikilinks` is defined to ignore (`WHERE r.confidence
    /// < 1.0`). The wrong edge was unreportable by construction (nw-290).
    ///
    /// Priority 6's conditional is the precise statement of that: reaching the
    /// title tier at all means NO filename tier matched. If the vault holds no
    /// file with that stem, the title is the only evidence and 1.0 is honest.
    /// If it does, the title match is a guess made AGAINST filename evidence
    /// and must not claim certainty.
    ///
    /// Priority 3 is new (nw-306). Directory scoping used to be exact-folder
    /// equality only, so `**Up:** [[_Overview]]` written one directory below
    /// its hub matched nothing: the same-folder tier saw the wrong folder and
    /// the global-stem tier required vault-wide uniqueness among 21 files named
    /// `_Overview.md`. 38 real hub links were reported broken.
    fn resolve(&self, target: &str, source_folder: &str) -> ResolveOutcome {
        let key = wikilink_lookup_key(target);
        if Path::new(target).is_absolute() {
            return self.resolve_exact_path(normalize_absolute_target(
                target,
                self.vault_root.as_deref(),
            ));
        }
        // nw-166: markdown links keep their extension (`[x](codebase-recon.md)`),
        // but `by_path` is built from extension-stripped paths and the stem/title
        // tiers never carry one. Without this, a same-folder markdown link
        // resolved to nothing and was reported as a broken link.
        let key = key.strip_suffix(".md").unwrap_or(&key).to_string();
        if key.is_empty() {
            return ResolveOutcome::Unresolved;
        }
        let source_folder_key = wikilink_lookup_key(source_folder);
        let scoped_key = if source_folder_key.is_empty() {
            key.clone()
        } else {
            format!("{source_folder_key}/{key}")
        };
        if self.ambiguous_paths.contains(&key) || self.ambiguous_paths.contains(&scoped_key) {
            return ResolveOutcome::Unresolved;
        }

        // Priority 1: path match — vault-relative first, then relative to the
        // SOURCE's folder.
        //
        // `by_path` is keyed on full vault-relative paths, so only the first
        // form ever matched. But `[[plans/Rollout Plan]]` written in
        // `Workspaces/ExampleProject/_Overview.md` is Obsidian's RELATIVE-path
        // syntax and means `Workspaces/ExampleProject/plans/Rollout Plan.md`.
        // Every path-qualified link in the vault therefore resolved to nothing —
        // 45 of them, all reported at confidence 0.0 (nw-100).
        //
        // Both forms are exact, unambiguous single-key lookups, so both score
        // 1.0 and priority ordering is preserved.
        if key.contains('/') {
            if let Some(&uid) = self.by_path.get(&key) {
                return ResolveOutcome::Resolved(vec![ResolveCandidate {
                    note_uid: uid.to_string(),
                    confidence: 1.0,
                }]);
            }
            if !source_folder.is_empty() {
                // `by_path` keys are lowercased; `folder` is stored raw.
                let scoped = format!("{}/{key}", wikilink_lookup_key(source_folder));
                if let Some(&uid) = self.by_path.get(&scoped) {
                    return ResolveOutcome::Resolved(vec![ResolveCandidate {
                        note_uid: uid.to_string(),
                        confidence: 1.0,
                    }]);
                }
                // nw-165: `.` and `..` segments never matched, because by_path
                // holds only normalized paths. `[[../notes/x]]` and
                // `[[../../../Backlog]]` were reported broken even though the
                // target existed.
                if (key.starts_with("..") || key.contains("/../") || key.contains("./"))
                    && let Some(normalized) =
                        normalize_relative(&wikilink_lookup_key(source_folder), &key)
                {
                    if self.ambiguous_paths.contains(&normalized) {
                        return ResolveOutcome::Unresolved;
                    }
                    if let Some(&uid) = self.by_path.get(&normalized) {
                        return ResolveOutcome::Resolved(vec![ResolveCandidate {
                            note_uid: uid.to_string(),
                            confidence: 1.0,
                        }]);
                    }
                }
            }
        }

        // Priority 2: same-folder filename stem.
        // A wikilink `[[target]]` in note F/x.md resolves to F/target.md.
        // This is the tier that lets sibling-relative links work without
        // forcing the user to add aliases or write the full path, and it now
        // runs ABOVE the title tiers — a filename is a stronger claim on a bare
        // `[[Name]]` than a heading is (nw-290).
        //
        // An EXACT, UNIQUE name scores 1.0 whichever tier finds it: when the
        // key is the filename stem of exactly one note and no other note
        // carries it as a title, there is nothing to be unsure about, and
        // Obsidian resolves it the same way. The 0.95 / 0.92 / 0.90 tiers
        // remain for a stem shared by several notes and narrowed by
        // proximity, which is a lower-confidence resolution.
        // Priorities 2-4 are one ladder over a BARE stem, extracted so the
        // path-qualified fallback below can RE-ENTER it (nw-343).
        if let Some(candidate) = self.resolve_bare_stem(&key, source_folder, true) {
            return ResolveOutcome::Resolved(vec![candidate]);
        }

        // Priority 5: unique global title. Full confidence ONLY when no file in
        // the vault carries this stem — see the tier table above for why.
        if let Some(uids) = self.by_title.get(&key)
            && uids.len() == 1
        {
            let confidence = if self.by_stem.contains_key(&key) {
                0.80
            } else {
                1.0
            };
            return ResolveOutcome::Resolved(vec![ResolveCandidate {
                note_uid: uids[0].to_string(),
                confidence,
            }]);
        }

        // Priority 6: alias match (unique → 0.7, ambiguous → split).
        if let Some(uids) = self.by_alias.get(&key) {
            if uids.len() == 1 {
                return ResolveOutcome::Resolved(vec![ResolveCandidate {
                    note_uid: uids[0].to_string(),
                    confidence: 0.7,
                }]);
            }
            return ResolveOutcome::Resolved(
                uids.iter()
                    .map(|u| ResolveCandidate {
                        note_uid: u.to_string(),
                        confidence: 0.7,
                    })
                    .collect(),
            );
        }

        // nw-165: path-qualified fallback to the filename stem, which is what
        // Obsidian does. by_stem / by_title / by_folder_stem are keyed on bare
        // names and can never contain a slash, so a path-qualified key that
        // missed by_path above could not match ANY later tier and was reported
        // as a genuinely broken link -- 40 such links in the reference vault
        // had an existing target.
        //
        // nw-343: that fix named the miss and then hard-coded a GLOBAL lookup as
        // the remedy, and both of its branches require `uids.len() == 1`. So a
        // path-qualified key whose basename is not globally unique matched
        // neither branch and died -- while the BARE form of the same link, from
        // the same folder, resolved at 0.92 via the nearest-ancestor tier, which
        // tolerates global ambiguity by design. Writing MORE of the path made
        // the link resolve LESS often. Not hypothetical: the reference vault has
        // 21 files named `_Overview.md`, so every path-qualified `_Overview`
        // link in it was dead. Re-enter the ladder instead.
        if key.contains('/')
            && let Some(base) = key.rsplit('/').find(|segment| !segment.is_empty())
            && base != key
        {
            // `exact: false`: only the basename matched, not the path the
            // author wrote, so this stays a lower-confidence resolution.
            if let Some(candidate) = self.resolve_bare_stem(base, source_folder, false) {
                return ResolveOutcome::Resolved(vec![candidate]);
            }
            // Below the exact-path tiers: only the filename was corroborated,
            // not the path component.
            if let Some(uids) = self.by_title.get(base)
                && uids.len() == 1
            {
                return ResolveOutcome::Resolved(vec![ResolveCandidate {
                    note_uid: uids[0].to_string(),
                    confidence: 0.85,
                }]);
            }
        }

        // Priority 8: ambiguous title match (was bundled inside the unique
        // title tier; now it's the last-resort tier so we always try alias /
        // same-folder first when the global title is non-unique).
        //
        // Deliberately NOT extended to ambiguous STEMS. Two same-named files in
        // unrelated folders are exactly the case the resolver should decline
        // rather than guess at — the ancestor tier above already narrows the
        // cases where the directory tree carries a real signal.
        if let Some(uids) = self.by_title.get(&key) {
            // Try same-folder narrowing inside the title-multiple case.
            let same_folder: Vec<&&str> = uids
                .iter()
                .filter(|u| self.folder_by_note.get(**u).copied().unwrap_or("") == source_folder)
                .collect();
            if same_folder.len() == 1 {
                return ResolveOutcome::Resolved(vec![ResolveCandidate {
                    note_uid: same_folder[0].to_string(),
                    confidence: 0.5,
                }]);
            }
            // Still ambiguous — split confidence across all candidates.
            return ResolveOutcome::Resolved(
                uids.iter()
                    .map(|u| ResolveCandidate {
                        note_uid: u.to_string(),
                        confidence: 1.0,
                    })
                    .collect(),
            );
        }

        ResolveOutcome::Unresolved
    }

    /// Priorities 2-4 as one reusable ladder over a BARE filename stem:
    /// same folder (0.95) -> nearest ancestor (0.92) -> unique global (0.90).
    ///
    /// Extracted by nw-343 so the path-qualified fallback can re-enter it with
    /// the key's basename. All three tiers key on the WHOLE key and
    /// `by_folder_stem`/`by_stem` are built from `Path::file_stem()`, so their
    /// keys can never contain `/` -- every one of them is a guaranteed miss for
    /// a path-qualified key, which is why the fallback exists at all.
    ///
    /// Note the ORDER of tolerances, which is the whole point: 0.95 and 0.92
    /// tolerate global ambiguity (they narrow by directory first), 0.90 does
    /// not. Jumping straight to 0.90's global-uniqueness test threw away the
    /// two tiers that could still have answered.
    ///
    /// With `exact`, a key that names exactly one note — its filename stem is
    /// unique in the vault and no OTHER note has it as a title — resolves at
    /// 1.0: an exact, unique match is a resolved link, not a lower tier.
    fn resolve_bare_stem(
        &self,
        key: &str,
        source_folder: &str,
        exact: bool,
    ) -> Option<ResolveCandidate> {
        if exact
            && let Some(uids) = self.by_stem.get(key)
            && let [uid] = uids.as_slice()
            && self
                .by_title
                .get(key)
                .is_none_or(|titled| titled.iter().all(|other| other == uid))
        {
            return Some(ResolveCandidate {
                note_uid: uid.to_string(),
                confidence: 1.0,
            });
        }
        // Priority 2: same-folder filename stem.
        if let Some(uids) = self
            .by_folder_stem
            .get(&(wikilink_lookup_key(source_folder), key.to_string()))
            && uids.len() == 1
        {
            return Some(ResolveCandidate {
                note_uid: uids[0].to_string(),
                confidence: 0.95,
            });
        }
        // Priority 3: nearest-ancestor filename stem (nw-306).
        if let Some(uid) = self.nearest_ancestor_stem(key, source_folder) {
            return Some(ResolveCandidate {
                note_uid: uid,
                confidence: 0.92,
            });
        }
        // Priority 4: global filename-stem match (Obsidian shortest-path).
        if let Some(uids) = self.by_stem.get(key)
            && uids.len() == 1
        {
            return Some(ResolveCandidate {
                note_uid: uids[0].to_string(),
                confidence: 0.9,
            });
        }
        None
    }

    /// Of the notes whose filename stem is `key`, return the one living in the
    /// DEEPEST folder that is an ancestor of `source_folder`. `None` when no
    /// candidate is an ancestor, or when two candidates tie at that depth.
    ///
    /// This is the vault's strongest structural signal — "the one nearest in
    /// the directory tree" — and nothing consulted it: the only directory tier
    /// was exact-folder string equality, and the global-stem tier required
    /// vault-wide uniqueness (nw-306).
    ///
    /// Comparison is COMPONENT-WISE, not `str::starts_with`: the latter would
    /// accept `Workspaces/Cortina` as an ancestor of
    /// `Workspaces/Cortina Precision/plans`. Both sides are lowercased and
    /// forward-slashed the way priority 1 already normalises paths.
    fn nearest_ancestor_stem(&self, key: &str, source_folder: &str) -> Option<String> {
        let uids = self.by_stem.get(key)?;
        let source = folder_components(source_folder);

        let mut best_depth: Option<usize> = None;
        let mut best: Option<&str> = None;
        let mut tied = false;
        for uid in uids {
            let folder = self.folder_by_note.get(uid).copied().unwrap_or("");
            let candidate = folder_components(folder);
            // The vault root (no components) is an ancestor of everything.
            if candidate.len() > source.len() || candidate[..] != source[..candidate.len()] {
                continue;
            }
            match best_depth {
                Some(depth) if candidate.len() < depth => {}
                Some(depth) if candidate.len() == depth => tied = true,
                _ => {
                    best_depth = Some(candidate.len());
                    best = Some(uid);
                    tied = false;
                }
            }
        }
        // Two notes with the same stem at the same ancestor depth carry equal
        // evidence. Declining is the honest answer; guessing is nw-290.
        if tied {
            return None;
        }
        best.map(|uid| uid.to_string())
    }

    fn resolve_exact_path(&self, path: Option<String>) -> ResolveOutcome {
        let Some(path) = path else {
            return ResolveOutcome::Unresolved;
        };
        let key = wikilink_lookup_key(&path);
        if self.ambiguous_paths.contains(&key) {
            return ResolveOutcome::Unresolved;
        }
        match self.by_path.get(&key) {
            Some(uid) => ResolveOutcome::Resolved(vec![ResolveCandidate {
                note_uid: (*uid).to_string(),
                confidence: 1.0,
            }]),
            None => ResolveOutcome::Unresolved,
        }
    }

    fn resolve_wikilink(&self, link: &RawWikilink, folder: &str) -> ResolvedWikilink {
        let outcome = if link.markdown_url {
            // The shared policy keeps explicit relative dot paths source-only,
            // while preserving the existing vault-relative tier for other
            // qualified paths. Refusal never falls through to a basename.
            let [first, second] =
                markdown_target_paths(&link.target, folder, self.vault_root.as_deref());
            if first
                .as_ref()
                .is_some_and(|path| self.ambiguous_paths.contains(&wikilink_lookup_key(path)))
            {
                ResolveOutcome::Unresolved
            } else {
                match self.resolve_exact_path(first) {
                    resolved @ ResolveOutcome::Resolved(_) => resolved,
                    ResolveOutcome::Unresolved => self.resolve_exact_path(second),
                }
            }
        } else {
            self.resolve(&link.target, folder)
        };
        let ResolveOutcome::Resolved(candidates) = outcome else {
            return ResolvedWikilink {
                targets: Vec::new(),
                unresolved: true,
            };
        };
        let confidence = candidates[0].confidence / candidates.len().max(1) as f32;
        let mut resolved = ResolvedWikilink {
            targets: Vec::new(),
            unresolved: false,
        };
        for candidate in candidates {
            if let Some(block) = link
                .heading_anchor
                .as_deref()
                .and_then(|anchor| anchor.strip_prefix('^'))
            {
                // `[[Note#^blk1]]` names a block, never a heading: it links
                // the note when the note declares that block id (or when the
                // note's block ids are not known to this pass).
                let declared = self
                    .blocks_by_note
                    .get(candidate.note_uid.as_str())
                    .is_none_or(|blocks| blocks.contains(&block.trim().to_lowercase()));
                if declared {
                    resolved
                        .targets
                        .push((candidate.note_uid, confidence, false));
                } else {
                    resolved.unresolved = true;
                }
            } else if let Some(anchor) = &link.heading_anchor {
                if anchor.trim().is_empty() {
                    // A bare `[[Note#]]` names the note itself.
                    resolved
                        .targets
                        .push((candidate.note_uid, confidence, false));
                } else if let Some(heading) = self.find_heading(&candidate.note_uid, anchor) {
                    resolved.targets.push((heading, confidence, true));
                } else {
                    resolved.unresolved = true;
                }
            } else {
                resolved
                    .targets
                    .push((candidate.note_uid, confidence, false));
            }
        }
        resolved
    }

    /// Resolve a heading anchor such as `Setup` or the path `Guide#Setup`.
    ///
    /// A heading is eligible only when its text has a slug. A segment names an
    /// eligible heading when it equals the heading's text slug or its stored
    /// (de-duplicated) slug.
    ///
    /// - R1: the anchor is split on `#` and each segment trimmed; a segment
    ///   that starts with `^` is a block reference and the anchor is
    ///   unresolved.
    /// - R2: each segment is slugified.
    /// - R3: a single non-empty segment binds to the first eligible heading
    ///   whose stored slug equals it, else to the first heading it names.
    /// - R4: with several non-empty segments, the last names the target and
    ///   the earlier ones must name its ancestors (nearest strictly shallower
    ///   preceding headings, counting every heading) in order, not
    ///   necessarily adjacent.
    /// - R5: only when the anchor contains `#` and R4 found nothing (an empty
    ///   segment included), the whole anchor may match a heading whose own
    ///   text contains `#` and whose text slug equals the slugified anchor.
    ///   A path always beats this whole-anchor match.
    fn find_heading(&self, note_uid: &str, anchor: &str) -> Option<String> {
        let headings = self.headings_by_note.get(note_uid)?;
        let raw: Vec<&str> = anchor.split('#').map(str::trim).collect();
        if raw.iter().any(|segment| segment.starts_with('^')) {
            return None;
        }
        let segments: Vec<String> = raw.iter().map(|s| slugify_anchor(s)).collect();
        let names = |heading: &LookupHeading<'_>, segment: &str| {
            !heading.base.is_empty() && (heading.base == segment || heading.slug == segment)
        };
        if let [segment] = segments.as_slice() {
            if segment.is_empty() {
                return None;
            }
            return headings
                .iter()
                .find(|h| !h.base.is_empty() && h.slug == segment.as_str())
                .or_else(|| headings.iter().find(|h| names(h, segment)))
                .map(|h| h.uid.to_string());
        }
        if segments.iter().all(|segment| !segment.is_empty()) {
            let (target, path) = segments.split_last()?;
            for heading in headings.iter() {
                if !names(heading, target) {
                    continue;
                }
                // Ancestors, nearest first, then compared outermost first.
                let mut ancestors: Vec<&LookupHeading<'_>> = Vec::new();
                let mut cursor = heading.parent;
                while let Some(parent) = cursor {
                    ancestors.push(&headings[parent]);
                    cursor = headings[parent].parent;
                }
                ancestors.reverse();
                let mut wanted = path.iter();
                let mut next = wanted.next();
                for ancestor in &ancestors {
                    if next.is_some_and(|segment| names(ancestor, segment)) {
                        next = wanted.next();
                    }
                }
                if next.is_none() {
                    return Some(heading.uid.to_string());
                }
            }
        }
        let whole = slugify_anchor(anchor);
        if whole.is_empty() {
            return None;
        }
        headings
            .iter()
            .find(|h| h.has_hash && h.base == whole)
            .map(|h| h.uid.to_string())
    }

    /// Resolve a single frontmatter reference (a note UID, a title, or a path)
    /// to exactly one note UID. Used by F11 typed-edge derivation. Tries, in
    /// order: exact known note UID, unique path match, unique title match.
    /// Returns `None` when the reference is unknown or ambiguous.
    fn resolve_one(&self, reference: &str) -> Option<String> {
        let raw = frontmatter_link_target(reference);
        if raw.is_empty() {
            return None;
        }
        // 1. Direct note UID (frontmatter may carry the canonical UID).
        if self.known_uids.contains(raw) {
            return Some(raw.to_string());
        }
        let key = wikilink_lookup_key(raw);
        if self.ambiguous_paths.contains(&key) {
            return None;
        }
        // 2. Path match (with/without extension).
        if let Some(&uid) = self.by_path.get(&key) {
            return Some(uid.to_string());
        }
        // 3. Unique title match.
        if let Some(uids) = self.by_title.get(&key)
            && uids.len() == 1
        {
            return Some(uids[0].to_string());
        }
        None
    }
}

/// The note a frontmatter relationship value names. Obsidian writes these as
/// links (`depends_on: "[[Projects/Billing|Billing]]"`), which never matched a
/// UID, path or title, so the edge was dropped and lint called it dangling.
/// The `[[...]]` wrapper, `|alias` and `#heading` are stripped only when the
/// value IS a link — a plain title such as `C# notes` is left alone.
pub(crate) fn frontmatter_link_target(reference: &str) -> &str {
    let raw = reference.trim();
    let Some(inner) = raw.strip_prefix("[[").and_then(|r| r.strip_suffix("]]")) else {
        return raw;
    };
    let inner = inner.split_once('|').map_or(inner, |(target, _)| target);
    let inner = inner.split_once('#').map_or(inner, |(target, _)| target);
    inner.trim()
}

/// F11: derive typed Note→Note relationship edges from frontmatter keys and
/// heading-grouped wikilinks.
///
/// Derivation rules:
/// - Frontmatter list keys map directly to edge types (values are note UIDs or
///   titles): `supersedes:` → [`EdgeType::Supersedes`], `depends_on:` →
///   [`EdgeType::DependsOn`], `caused_by:` → [`EdgeType::CausedBy`],
///   `relates_to:` → [`EdgeType::RelatesTo`].
/// - A wikilink appearing under a section whose heading (case-insensitively)
///   is "Supersedes" → [`EdgeType::Supersedes`]; "Depends on"/"Depends" →
///   [`EdgeType::DependsOn`]; "See also"/"Related" → [`EdgeType::RelatesTo`].
/// - Ungrouped wikilinks stay generic WIKILINK edges (untouched here).
///
/// Self-edges and duplicates are dropped. Confidence is 1.0 (explicit author
/// intent). Frontmatter references that don't resolve to a unique note are
/// skipped silently (surfaced later by `dangling_relationships` lint only when
/// the edge was created with a known target).
fn derive_typed_edges(notes: &[NoteContext], lookup: &WikilinkLookup<'_>) -> Vec<ResolvedEdge> {
    use std::collections::HashSet;

    let mut edges: Vec<ResolvedEdge> = Vec::new();
    let mut seen: HashSet<(String, String, &'static str)> = HashSet::new();

    let mut push_edge = |src: &str, tgt: &str, et: EdgeType, edges: &mut Vec<ResolvedEdge>| {
        if src == tgt {
            return;
        }
        let key = (src.to_string(), tgt.to_string(), et.rel_table_name());
        if !seen.insert(key) {
            return;
        }
        edges.push(ResolvedEdge {
            source_uid: src.to_string(),
            target_uid: tgt.to_string(),
            edge_type: et,
            confidence: 1.0,
            link_type: None,
            evidence: Vec::new(),
        });
    };

    for ctx in notes {
        // (a) Frontmatter keys.
        for (fm_key, edge_type) in [
            ("supersedes", EdgeType::Supersedes),
            ("depends_on", EdgeType::DependsOn),
            ("caused_by", EdgeType::CausedBy),
            ("relates_to", EdgeType::RelatesTo),
        ] {
            for reference in frontmatter_list(&ctx.frontmatter, fm_key) {
                if let Some(target_uid) = lookup.resolve_one(&reference) {
                    push_edge(&ctx.note_uid, &target_uid, edge_type, &mut edges);
                }
            }
        }

        // (b) Heading-grouped wikilinks.
        for wl in &ctx.wikilinks {
            let Some(heading) = ctx
                .section_heading_text
                .get(wl.section_idx)
                .and_then(|h| h.as_deref())
            else {
                continue;
            };
            let Some(edge_type) = heading_to_edge_type(heading) else {
                continue;
            };
            // A heading-grouped reference must not derive a note edge from
            // a missing anchor after the ordinary wikilink was marked broken.
            if lookup.resolve_wikilink(wl, &ctx.folder).unresolved {
                continue;
            }
            // Resolve the wikilink target to a note via the shared resolver.
            if let ResolveOutcome::Resolved(candidates) = lookup.resolve(&wl.target, &ctx.folder)
                && candidates.len() == 1
            {
                push_edge(
                    &ctx.note_uid,
                    &candidates[0].note_uid,
                    edge_type,
                    &mut edges,
                );
            }
        }
    }

    edges
}

/// Map a (lowercased) section heading to a typed edge, or `None` if the heading
/// is not a recognised relationship group.
fn heading_to_edge_type(heading_lc: &str) -> Option<EdgeType> {
    match heading_lc.trim() {
        "supersedes" => Some(EdgeType::Supersedes),
        "depends on" | "depends" | "dependencies" => Some(EdgeType::DependsOn),
        "see also" | "related" => Some(EdgeType::RelatesTo),
        _ => None,
    }
}

/// Extract a frontmatter value as a list of strings. Accepts a YAML/JSON array
/// (`supersedes: [A, B]`) or a single scalar (`supersedes: A`). Non-string
/// elements are skipped. Returns empty when the key is absent.
fn frontmatter_list(frontmatter: &serde_json::Value, key: &str) -> Vec<String> {
    match frontmatter.get(key) {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                vec![]
            } else {
                vec![t.to_string()]
            }
        }
        _ => vec![],
    }
}

/// Slugify a wikilink anchor using the same algorithm the parser uses for
/// heading slugs. Reuses the parser's logic to avoid drift.
fn slugify_anchor(anchor: &str) -> String {
    nestweaver_parser::markdown::slugify(anchor.trim())
}

/// Render a `SystemTime` as RFC 3339-ish UTC string. Falls back to None on
/// pre-epoch dates.
fn format_modified_system_time(t: std::time::SystemTime) -> Option<String> {
    let duration = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    let whole = format_system_time(t)?;
    Some(format!(
        "{}.{:09}Z",
        whole.strip_suffix('Z')?,
        duration.subsec_nanos()
    ))
}

fn format_system_time(t: std::time::SystemTime) -> Option<String> {
    let duration = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    let secs = duration.as_secs() as i64;
    // Minimal RFC-3339 formatter to avoid pulling in chrono.
    let (year, month, day, hour, minute, second) = secs_to_ymd_hms(secs);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

/// Convert Unix seconds to (year, month, day, hour, minute, second) UTC.
/// Civil-from-days algorithm by Howard Hinnant — accurate for 1900..9999.
fn secs_to_ymd_hms(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;
    let second = (secs_of_day % 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y } as i32;
    (year, m, d, hour, minute, second)
}

// ── Taxonomy alias ingestion ───────────────────────────────────────────────

/// Candidate taxonomy file locations within a vault root, in priority order.
const TAXONOMY_FILES: &[&str] = &["_taxonomy.md", "taxonomy.md", "_brain/taxonomy.md"];

/// Parse alias mappings from a vault's taxonomy file, reading via a
/// [`ContentReader`]. This is the reader-agnostic version used by both
/// local-mode and server-mode indexers — server mode has no on-disk working
/// tree, so direct `fs::read_to_string` would fail.
fn load_taxonomy_aliases_from_reader(
    reader: &dyn crate::content_reader::ContentReader,
) -> HashMap<String, Vec<String>> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();

    for name in TAXONOMY_FILES {
        let Ok(content) = reader.read_file(Path::new(name)) else {
            continue;
        };

        parse_taxonomy_content(&content, &mut aliases);

        // Only process the first taxonomy file found.
        break;
    }

    aliases
}

/// Parse alias mappings from a vault's taxonomy file.
///
/// Returns a map of `canonical_name → [alias1, alias2, ...]`. Two formats
/// are supported (both can coexist in the same file):
///
/// **YAML frontmatter** — the frontmatter must have an `aliases` mapping where
/// each key is a canonical name and each value is a list of alias strings:
///
/// ```yaml
/// ---
/// aliases:
///   Authentication: [Auth, AuthSvc]
///   Device Pairing: [Pairing, BT Pairing]
/// ---
/// ```
///
/// **Inline arrow notation** — body lines of the form `Alias -> CanonicalName`:
///
/// ```markdown
/// Auth -> Authentication
/// BT Pairing -> Device Pairing
/// ```
///
/// Both formats add to the same map; the frontmatter format is processed first.
fn load_taxonomy_aliases(vault_root: &Path) -> HashMap<String, Vec<String>> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();

    for name in TAXONOMY_FILES {
        let path = vault_root.join(name);
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };

        parse_taxonomy_content(&content, &mut aliases);

        // Only process the first taxonomy file found.
        break;
    }

    aliases
}

/// Parse taxonomy alias content from a string, appending to `aliases`.
/// Shared by both the filesystem and reader-based taxonomy loaders.
fn parse_taxonomy_content(content: &str, aliases: &mut HashMap<String, Vec<String>>) {
    // Parse YAML frontmatter for `aliases:` mapping.
    let (frontmatter, body) = nestweaver_parser::markdown::split_frontmatter(content);
    if let Some(fm) = frontmatter
        && let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(fm)
        && let Some(mapping) = yaml.get("aliases").and_then(|v| v.as_mapping())
    {
        for (key, value) in mapping {
            if let (Some(canonical), Some(alias_list)) = (key.as_str(), value.as_sequence()) {
                let alts: Vec<String> = alias_list
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !alts.is_empty() {
                    aliases
                        .entry(canonical.trim().to_string())
                        .or_default()
                        .extend(alts);
                }
            }
        }
    }

    // Parse inline `Alias -> CanonicalName` lines from the body.
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((alias_part, canonical_part)) = trimmed.split_once("->") {
            let alias = alias_part.trim();
            let canonical = canonical_part.trim();
            if !alias.is_empty() && !canonical.is_empty() {
                aliases
                    .entry(canonical.to_string())
                    .or_default()
                    .push(alias.to_string());
            }
        }
    }
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[test]
    fn crlf_taxonomy_frontmatter_and_body() {
        let mut aliases = std::collections::HashMap::new();
        super::parse_taxonomy_content(
            "---\r\naliases:\r\n  Canonical: [First, Second]\r\n---\r\nThird -> Canonical\r\n",
            &mut aliases,
        );
        assert_eq!(aliases["Canonical"], ["First", "Second", "Third"]);
    }

    #[test]
    fn legacy_flat_skipped_notes_stay_visible_until_a_full_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let path = crate::sidecar_path(&db, super::SKIPPED_NOTES_SIDECAR_SUFFIX);
        std::fs::write(
            &path,
            r#"{
                "version": 1,
                "skipped": [{"path": "lost.md", "reason": "unreadable"}],
                "notes_near_size_limit": [{"path": "big.md", "bytes": 9}],
                "skipped_truncated": true,
                "near_limit_truncated": false
            }"#,
        )
        .unwrap();
        let (skipped, near) = super::skipped_notes_status_json(Some(&db));
        assert_eq!(skipped["count"], 1);
        assert_eq!(skipped["paths"][0], "lost.md");
        assert_eq!(skipped["truncated"], true);
        assert_eq!(near["count"], 1);
        assert_eq!(near["truncated"], false);

        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        super::persist_skipped_notes_replace(Some(&db), &vault, &[], &[], &[]);
        let (skipped, _) = super::skipped_notes_status_json(Some(&db));
        assert_eq!(skipped["count"], 0);
        assert_eq!(skipped["truncated"], false);
    }

    /// nw-196: one predicate, on either side of the daemon wire. Only a
    /// `.brainignore` match is "requested"; an unreadable or oversized note
    /// is not, even when its code is `ignored` with another reason.
    #[test]
    fn excluded_by_request_is_only_a_brainignore_match_on_both_sides_of_the_wire() {
        assert!(skip_excluded_by_request(
            SkipReasonCode::Ignored,
            BRAINIGNORE_SKIP_REASON
        ));
        assert!(skip_wire_excluded_by_request(
            "ignored",
            BRAINIGNORE_SKIP_REASON
        ));
        assert!(!skip_excluded_by_request(
            SkipReasonCode::Ignored,
            "some other ignore"
        ));
        assert!(!skip_wire_excluded_by_request(
            "read_error",
            BRAINIGNORE_SKIP_REASON
        ));
        assert!(!skip_wire_excluded_by_request("oversized", "too big"));
        assert!(!skip_wire_excluded_by_request(
            "not-a-code",
            BRAINIGNORE_SKIP_REASON
        ));
    }

    /// nw-959: which skip rows are a coverage loss, over every code.
    #[test]
    fn skip_degrades_coverage_exempts_only_policy_rows() {
        use SkipReasonCode as C;
        let pruned = format!(
            "{} (node_modules); rename it",
            crate::index::VAULT_PRUNED_DIR_ROW_PREFIX
        );
        let symlink = format!(
            "{}directory is not followed",
            crate::index::SYMLINK_ROW_PREFIX
        );
        let ignore_file = format!(
            "{}.gitignore` could not be applied",
            crate::index::IGNORE_FILE_ROW_PREFIX
        );
        let configured = [
            crate::index::CONFIGURED_DIR_EXCLUDE_ROW_PREFIX,
            crate::index::CONFIGURED_FILE_EXCLUDE_PATTERN_ROW_PREFIX,
            crate::index::CONFIGURED_FILE_EXCLUDE_ROW_PREFIX,
        ]
        .map(|prefix| format!("{prefix} `[[repos]] exclude` glob"));
        for reason in &configured {
            assert!(!skip_degrades_coverage(C::Ignored, reason), "{reason}");
        }
        let exempt = [
            (C::Ignored, BRAINIGNORE_SKIP_REASON),
            (C::Ignored, pruned.as_str()),
            (C::Unsupported, symlink.as_str()),
        ];
        for (code, reason) in exempt {
            assert!(!skip_degrades_coverage(code, reason), "{code:?} {reason}");
        }
        let degrading = [
            (C::Ignored, "tracked by git but dropped by the indexer"),
            (C::Ignored, ignore_file.as_str()),
            (C::Unsupported, "unsupported file type"),
            (C::Oversized, "too large"),
            (C::Binary, "binary"),
            (C::ReadError, "directory `d` could not be read"),
            (C::ReadError, symlink.as_str()),
            (C::ParseError, "bad"),
            (C::Cancelled, "cancelled"),
            (C::Other, "watch reconciliation pending"),
            (C::Other, symlink.as_str()),
            (C::Oversized, BRAINIGNORE_SKIP_REASON),
        ];
        for (code, reason) in degrading {
            assert!(skip_degrades_coverage(code, reason), "{code:?} {reason}");
        }
        assert!(!vault_coverage_degraded(&[]));
        assert!(vault_coverage_degraded(&[SkippedFile::new(
            ".gitignore",
            C::Ignored,
            ignore_file.clone()
        )]));
        // The wire form agrees, and an unknown code degrades.
        assert!(!skip_wire_degrades_coverage("unsupported", &symlink));
        assert!(skip_wire_degrades_coverage("ignored", &ignore_file));
        assert!(skip_wire_degrades_coverage("not-a-code", &symlink));
    }

    use super::*;
    use std::fs;

    fn make_vault(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(&root).unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, content).unwrap();
        }
        (dir, root)
    }

    #[test]
    fn markdown_url_paths_resolve_exact_uids_and_preserve_literal_percent_wikilinks() {
        let (_dir, root) = make_vault(&[
            ("source.md", "# Source\n"),
            ("Target Space.md", "# Target Space\n"),
            (
                "nested/source.md",
                "# Nested Source\n\n[up](../Target%20Space.md)\n[root](nested/Repeat.md)\n",
            ),
            ("Café.md", "# Café\n"),
            ("Repeat.md", "# Root Repeat\n"),
            ("nested/Repeat.md", "# Nested Repeat\n"),
            ("Literal%20Name.md", "# Literal\n"),
            ("Heading Note.md", "# Heading Note\n\n## Specific\n"),
            ("Block.md", "# Block\n\nparagraph ^anchor\n"),
        ]);
        let root = fs::canonicalize(root).unwrap();
        let absolute = root.join("nested/Repeat.md");
        fs::write(root.join("source.md"), format!(
            "# Source\n\n[space](Target%20Space.md)\n[unicode](Caf%C3%A9.md)\n[absolute]({})\n[[Literal%20Name]]\n[heading](Heading%20Note.md#specific)\n[[Block#^anchor]]\n", absolute.display()
        )).unwrap();
        let (_, store) = index_markdown_directory_in_memory(&root, "owned", "v").unwrap();
        let notes = store.list_notes(None).unwrap();
        let uid = |path: &str| {
            notes
                .iter()
                .find(|note| note.file_path == path)
                .unwrap()
                .uid
                .clone()
        };
        let vault = store.list_vaults(None).unwrap().remove(0);
        let edges = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_NOTE", "dst:Note")
            .unwrap();
        let targets: HashSet<_> = edges.iter().map(|edge| edge.1.clone()).collect();
        assert_eq!(
            targets,
            HashSet::from([
                uid("Target Space.md"),
                uid("Café.md"),
                uid("nested/Repeat.md"),
                uid("Literal%20Name.md"),
                uid("Block.md"),
            ])
        );
        assert!(edges.iter().any(|edge| edge.4 == "Target%20Space.md"));
        assert!(
            edges
                .iter()
                .any(|edge| edge.4 == absolute.to_string_lossy())
        );
        assert!(edges.iter().all(|edge| edge.2 == 1.0));
        let headings = store.list_headings_by_vault(&vault.uid).unwrap();
        let expected = headings
            .iter()
            .find(|heading| {
                heading.note_uid == uid("Heading Note.md") && heading.slug == "specific"
            })
            .unwrap();
        let heading_edges = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_HEADING", "dst:Heading")
            .unwrap();
        assert_eq!(heading_edges.len(), 1);
        assert_eq!(heading_edges[0].1, expected.uid);
        assert!(store.all_unresolved_wikilinks().unwrap().is_empty());
    }

    #[test]
    fn markdown_dot_relative_paths_bind_only_to_the_source_folder() {
        let (_dir, root) = make_vault(&[
            ("Target.md", "# Root Target\n"),
            ("Target Space.md", "# Root Space\n"),
            ("Missing.md", "# Root Homonym\n"),
            ("nested/Target.md", "# Sibling Target\n"),
            ("nested/Target Space.md", "# Sibling Space\n"),
            (
                "nested/source.md",
                "# Source\n\n[dot](./Target.md)\n[internal](child/../Target.md)\n[encoded](./Target%20Space.md)\n[missing](./Missing.md)\n[internal missing](child/../Missing.md)\n[parent](../Target.md)\n[vault](nested/Target.md)\n",
            ),
        ]);
        let (_, store) = index_markdown_directory_in_memory(&root, "owned", "v").unwrap();
        let notes = store.list_notes(None).unwrap();
        let uid = |path: &str| {
            notes
                .iter()
                .find(|note| note.file_path == path)
                .unwrap()
                .uid
                .clone()
        };
        let vault = store.list_vaults(None).unwrap().remove(0);
        let edges = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_NOTE", "dst:Note")
            .unwrap();
        for (raw, path) in [
            ("./Target.md", "nested/Target.md"),
            ("child/../Target.md", "nested/Target.md"),
            ("./Target%20Space.md", "nested/Target Space.md"),
            ("../Target.md", "Target.md"),
            ("nested/Target.md", "nested/Target.md"),
        ] {
            let matches: Vec<_> = edges.iter().filter(|edge| edge.4 == raw).collect();
            assert_eq!(matches.len(), 1, "exactly one edge for {raw}");
            assert_eq!(matches[0].1, uid(path), "wrong exact Note for {raw}");
            assert_eq!(matches[0].2, 1.0);
        }
        assert_eq!(edges.len(), 5);
        let unresolved: HashSet<_> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|row| row.4)
            .collect();
        assert_eq!(
            unresolved,
            HashSet::from([
                "./Missing.md".to_string(),
                "child/../Missing.md".to_string(),
            ])
        );
        for target in ["./Target.md", "child/../Target.md"] {
            assert!(
                !wikilink_target_affected(
                    target,
                    "nested/source.md",
                    &HashSet::from(["target.md".to_string()]),
                    Some(&root),
                ),
                "a root homonym is not the explicit relative target"
            );
            assert!(wikilink_target_affected(
                target,
                "nested/source.md",
                &HashSet::from(["nested/target.md".to_string()]),
                Some(&root),
            ));
        }
    }

    #[test]
    fn markdown_dot_relative_relink_never_borrows_a_root_homonym() {
        let (_dir, root) = make_vault(&[
            ("Target.md", "# Root Homonym\n"),
            (
                "nested/source.md",
                "# Source\n\n[dot](./Target.md)\n[internal](child/../Target.md)\n",
            ),
        ]);
        let root = fs::canonicalize(root).unwrap();
        let store = GraphStore::in_memory().unwrap();
        index_markdown_directory_with_store(
            &store,
            &root,
            &root.join("unused.lbug"),
            "owned",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 2);
        // Hold the source outside the since scan: only dependency closure can
        // repair its links as the sibling appears or changes identity.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        let refresh = || {
            index_markdown_directory_since_with_store_and_ignore(
                &store,
                &root,
                "owned",
                "v",
                since,
                &[],
            )
            .unwrap();
        };
        let assert_sibling_edges = || {
            let notes = store.list_notes(None).unwrap();
            let sibling = notes
                .iter()
                .find(|note| note.file_path == "nested/Target.md")
                .unwrap();
            let vault = store.list_vaults(None).unwrap().remove(0);
            let edges = store
                .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_NOTE", "dst:Note")
                .unwrap();
            assert_eq!(edges.len(), 2);
            assert!(
                edges
                    .iter()
                    .all(|edge| edge.1 == sibling.uid && edge.2 == 1.0)
            );
            assert!(store.all_unresolved_wikilinks().unwrap().is_empty());
        };
        fs::write(root.join("nested/Target.md"), "# Sibling\n").unwrap();
        refresh();
        assert_sibling_edges();
        fs::rename(root.join("nested/Target.md"), root.join("nested/Moved.md")).unwrap();
        refresh();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 2);
        fs::rename(root.join("nested/Moved.md"), root.join("nested/Target.md")).unwrap();
        refresh();
        assert_sibling_edges();
        fs::remove_file(root.join("nested/Target.md")).unwrap();
        refresh();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 2);
        fs::write(root.join("nested/Target.md"), "# Recreated Sibling\n").unwrap();
        refresh();
        assert_sibling_edges();
    }

    #[test]
    fn markdown_url_paths_refuse_unsafe_and_missing_targets_without_basename_fallback() {
        let (_dir, root) = make_vault(&[
            ("source.md", "# Source\n"),
            ("Target.md", "# Target\n"),
            ("Target Space.md", "# Space\n"),
        ]);
        let root = fs::canonicalize(root).unwrap();
        let invalid = [
            "missing/Target.md".to_string(),
            "Target%2520Space.md".to_string(),
            "Target%GG.md".to_string(),
            "%2e%2e/Target.md".to_string(),
            "nested%2fTarget.md".to_string(),
            "nested%5cTarget.md".to_string(),
            "Target%00.md".to_string(),
            "Target%FF.md".to_string(),
            "../../Target.md".to_string(),
            format!("{}-other/Target.md", root.display()),
            format!("{}/../Target.md", root.display()),
        ];
        fs::write(
            root.join("source.md"),
            format!(
                "# Source\n\n{}",
                invalid
                    .iter()
                    .enumerate()
                    .map(|(i, target)| format!("[bad{i}]({target})\n"))
                    .collect::<String>()
            ),
        )
        .unwrap();
        let (_, store) = index_markdown_directory_in_memory(&root, "owned", "v").unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        let unresolved = store.all_unresolved_wikilinks().unwrap();
        assert_eq!(unresolved.len(), invalid.len());
        let targets: HashSet<_> = unresolved.iter().map(|row| row.4.clone()).collect();
        for target in invalid {
            assert!(targets.contains(&target), "missing diagnostic {target}");
        }
    }

    #[test]
    fn wikilinks_normalize_unicode_and_refuse_colliding_names() {
        let (_dir, root) = make_vault(&[
            ("Cafe\u{301}.md", "# First\n"),
            ("Übung.md", "# Second\n"),
            (
                "source.md",
                "# Source\n\n[[Café]] [[café]] [[U\u{308}bung]]\n",
            ),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert!(result.resolved_link_edges >= 2);
        assert_eq!(result.unresolved_link_occurrences, 0);

        // Simulate both spellings in memory, including on filesystems that
        // cannot create the two names independently.
        let (_, store) = index_markdown_directory_in_memory(&root, "other", "v").unwrap();
        let notes = store.list_notes(None).unwrap();
        let mut first = note_context_from_stored(&notes[0], Vec::new());
        let mut second = note_context_from_stored(&notes[1], Vec::new());
        first.rel_path = "Café.md".into();
        second.rel_path = "Cafe\u{301}.md".into();
        let contexts = [first, second];
        let lookup = WikilinkLookup::build(&contexts, Some(&root));
        assert!(matches!(
            lookup.resolve("Café", ""),
            ResolveOutcome::Unresolved
        ));
        assert!(
            matches!(lookup.resolve("../Café", "sub"), ResolveOutcome::Unresolved),
            "normalizing a dot path must not select one colliding target"
        );

        // The incremental watcher must revisit a source that uses a
        // different normalization form when its target is renamed.
        let mut affected = HashSet::new();
        add_note_identity(&mut affected, "First", "Cafe\u{301}.md", &[]);
        assert!(wikilink_target_affected(
            "Café",
            "source.md",
            &affected,
            Some(&root)
        ));
    }

    #[test]
    fn markdown_url_path_identity_refuses_case_collisions() {
        let (_dir, root) = make_vault(&[("one.md", "# One\n"), ("two.md", "# Two\n")]);
        let (_, store) = index_markdown_directory_in_memory(&root, "owned", "v").unwrap();
        let notes = store.list_notes(None).unwrap();
        let mut first = note_context_from_stored(&notes[0], Vec::new());
        let mut second = note_context_from_stored(&notes[1], Vec::new());
        first.rel_path = "Case.md".into();
        second.rel_path = "case.md".into();
        let contexts = [first, second];
        let lookup = WikilinkLookup::build(&contexts, Some(&root));
        assert!(matches!(
            lookup.resolve_exact_path(Some("Case.md".into())),
            ResolveOutcome::Unresolved
        ));
    }

    #[cfg(unix)]
    #[test]
    fn markdown_absolute_url_cannot_follow_an_outside_vault_symlink() {
        let (dir, root) = make_vault(&[("source.md", "# Source\n"), ("Target.md", "# Local\n")]);
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("Target.md"), "# Outside\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("jump")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        fs::write(
            root.join("source.md"),
            format!("# Source\n\n[escape]({}/jump/Target.md)\n", root.display()),
        )
        .unwrap();
        let (_, store) = index_markdown_directory_in_memory(&root, "owned", "v").unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 1);
        assert!(
            store
                .list_notes(None)
                .unwrap()
                .iter()
                .all(|note| note.title != "Outside")
        );
    }

    #[test]
    fn markdown_url_relink_tracks_unchanged_sources_after_target_add_delete_and_recreation() {
        let (_dir, root) = make_vault(&[("source.md", "# Source\n")]);
        let root = fs::canonicalize(root).unwrap();
        fs::write(
            root.join("source.md"),
            format!(
                "# Source\n\n[space](Target%20Space.md)\n[absolute]({}/nested/Repeat.md)\n",
                root.display()
            ),
        )
        .unwrap();
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 2);
        // Exclude the unchanged source from the since scan. Only dependency
        // closure may bring it back when an encoded/absolute target appears.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("Target Space.md"), "# Space\n").unwrap();
        fs::write(root.join("nested/Repeat.md"), "# Repeat\n").unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            since,
            &[],
        )
        .unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 2);
        assert!(store.all_unresolved_wikilinks().unwrap().is_empty());
        let vault = store.list_vaults(None).unwrap().remove(0);
        let expected: HashSet<_> = store
            .list_notes(None)
            .unwrap()
            .iter()
            .filter(|note| note.file_path != "source.md")
            .map(|note| note.uid.clone())
            .collect();
        let actual: HashSet<_> = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_NOTE", "dst:Note")
            .unwrap()
            .iter()
            .map(|edge| edge.1.clone())
            .collect();
        assert_eq!(actual, expected);
        fs::rename(root.join("Target Space.md"), root.join("Renamed.md")).unwrap();
        fs::remove_file(root.join("nested/Repeat.md")).unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            since,
            &[],
        )
        .unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        assert_eq!(store.all_unresolved_wikilinks().unwrap().len(), 2);
        fs::rename(root.join("Renamed.md"), root.join("Target Space.md")).unwrap();
        fs::write(root.join("nested/Repeat.md"), "# Repeat\n").unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            since,
            &[],
        )
        .unwrap();
        let actual: HashSet<_> = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_NOTE", "dst:Note")
            .unwrap()
            .iter()
            .map(|edge| edge.1.clone())
            .collect();
        assert_eq!(actual, expected);
        assert!(store.all_unresolved_wikilinks().unwrap().is_empty());
    }

    /// nw-339 does NOT reproduce, and the fallback it asks for would be actively
    /// harmful — so this pins the opposite: a headingless note IS searchable,
    /// and adding a whole-body fallback Section would double-index it.
    ///
    /// The stated mechanism ("a note with no `#` heading produces no Section")
    /// is false at the parser: `extract_sections` emits a preamble covering the
    /// WHOLE body when `headings` is empty, which
    /// `note_with_only_preamble_has_one_section` already pins. The observation
    /// behind the ticket is explained by the other half — a file that is almost
    /// entirely FRONTMATTER — and `6d99b96d` fixed that by indexing
    /// `frontmatter_raw` as a fourth candidate shape. That commit is not an
    /// ancestor of v8.0.0, which is the build the measurement was taken on.
    ///
    /// RESIDUAL, and it is real: `frontmatter_raw` is an additive column with no
    /// backfill, so it is NULL for every note indexed by 8.0.0 and both
    /// collectors `continue` past a `None`. Upgrading without a full reindex
    /// preserves the exact symptom and says nothing. Filed separately.
    #[test]
    fn a_headingless_note_is_searchable_and_indexed_exactly_once() {
        let (_dir, root) = make_vault(&[(
            "backlog.md",
            "---\nstatus: open\nid: nw-339\n---\n\nloadbearing prose with no heading at all.\n",
        )]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        assert!(result.headings_count == 0, "precondition: no headings");
        assert_eq!(
            result.sections_count, 1,
            "the whole body is ONE preamble section — a fallback section would \
             make this 2 and double-count every headingless note in \
             `count_patterns` and in `sections_count`"
        );

        let body = store
            .regex_search("loadbearing", None, None, Some(10), Some(5_000))
            .unwrap();
        assert_eq!(
            body.results.len(),
            1,
            "the body must be searchable EXACTLY ONCE: {:?}",
            body.results
        );

        // And the frontmatter is reachable too — the half that actually
        // explained the reported observation.
        let fm = store
            .regex_search("nw-339", None, None, Some(10), Some(5_000))
            .unwrap();
        assert!(
            !fm.results.is_empty(),
            "frontmatter must be an exact-match candidate shape (6d99b96d)"
        );
    }

    /// nw-345: a single run produced TWO numbers for "unresolved links" and
    /// disclosed neither definition — the indexer counted OCCURRENCES,
    /// `doc-stats` and `broken-links` count DISTINCT TARGETS. Both are
    /// defensible; having both under one name is not. Same class as nw-297
    /// (page-count vs population-count) and nw-321 (`total` post-filter,
    /// `total_available` pre-filter).
    ///
    /// There are THREE populations, not two. The middle one — distinct
    /// (section, target), which is what the `UnresolvedWikilink` uid is derived
    /// from — was never reported anywhere, and it is why the gap between the
    /// two published numbers is not a clean factor.
    ///
    /// This fixture forces all three apart on purpose: the same dangling target
    /// is written twice in one section of one note, once more in a second
    /// section of that note, and once from a second note.
    /// Occurrences = 4. (section, target) = 3. (note, target) = 2.
    #[test]
    fn every_unresolved_link_population_is_named_and_reported() {
        let (_dir, root) = make_vault(&[
            (
                "a.md",
                "# A\n\nSee [[nowhere]] and [[nowhere]].\n\n## Later\n\nAnd [[nowhere]].\n",
            ),
            ("b.md", "# B\n\nAlso [[nowhere]].\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        assert_eq!(
            result.unresolved_link_occurrences, 4,
            "the indexer counts every unresolved link INSTANCE"
        );
        assert_eq!(
            result.unresolved_link_section_targets, 3,
            "the graph stores one UnresolvedWikilink per (section, target), so \
             the two links in one section collapse — this is the population that \
             was never reported and that explains the gap"
        );
        assert_eq!(
            result.unresolved_link_targets, 2,
            "broken_wikilinks dedupes by (source note, link text)"
        );

        // The contract: a consumer must be able to read the published
        // populations off EITHER surface and never have to infer one from
        // another.
        let stats = crate::brain_docgraph::doc_stats(&store, 5).unwrap();
        assert_eq!(stats.unresolved_link_targets, 2);
        assert_eq!(stats.unresolved_link_section_targets, 3);

        // Precondition: the fixture must actually separate them, or every
        // assertion above passes vacuously.
        assert!(
            result.unresolved_link_occurrences > result.unresolved_link_section_targets
                && result.unresolved_link_section_targets > result.unresolved_link_targets,
            "fixture must force OCCURRENCES > SECTION TARGETS > TARGETS"
        );
    }

    /// nw-345: OCCURRENCES are deliberately NOT offered by `doc_stats`. The
    /// graph stores one node per (section, target) and nothing records an
    /// instance count, so any occurrence number produced from the store would
    /// be a proxy presented as a measurement — which is the exact defect this
    /// work exists to close. The indexer is the only honest source, and it
    /// reports them.
    #[test]
    fn doc_stats_does_not_invent_an_occurrence_count() {
        let (_dir, root) = make_vault(&[(
            "a.md",
            "# A\n\nSee [[nowhere]] and [[nowhere]] and [[nowhere]].\n",
        )]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.unresolved_link_occurrences, 3);

        let stats = crate::brain_docgraph::doc_stats(&store, 5).unwrap();
        let json = serde_json::to_value(&stats).unwrap();
        assert!(
            json.get("unresolved_link_occurrences").is_none(),
            "doc_stats must not publish a number the graph cannot support: {json}"
        );
        // What it CAN support, it publishes, and both collapse to 1 here.
        assert_eq!(stats.unresolved_link_section_targets, 1);
        assert_eq!(stats.unresolved_link_targets, 1);
    }

    /// nw-344: the double condition that makes silent link loss DETECTABLE.
    /// A link that is neither an edge nor a broken row is invisible on BOTH
    /// surfaces at once -- a health tool reporting nothing wrong because it
    /// never saw the link. A test asserting only (a) would still permit that.
    ///
    /// LINK COUNT IN == EDGES OUT PLUS BROKEN ROWS.
    ///
    /// On the ticket's stated cause, honestly: `ad946989`'s nearest-ancestor
    /// tier cannot be what repaired this shape. `nearest_ancestor_stem` compares
    /// folder components element-wise SPECIFICALLY to reject
    /// `Workspaces/Cortina` as an ancestor of `Workspaces/Cortina Precision/...`
    /// -- that pair is the verbatim counter-example in its own doc comment. The
    /// invariant below is still the right one; the narrative was not.
    #[test]
    fn every_link_becomes_an_edge_or_a_broken_row() {
        // The Cortina Precision shape: a workspace hub whose links are
        // path-qualified relative to its own folder, plus a sibling workspace
        // sharing the `_Overview` stem so no tier can resolve by global
        // uniqueness.
        let (_dir, root) = make_vault(&[
            (
                "Workspaces/Cortina Precision/_Overview.md",
                "# Cortina Precision\n\n\
                 - [[plans/rollout]]\n\
                 - [[notes/2026-08/research/recon]]\n\
                 - [[brand-proposal-sprint/README]]\n\
                 - [[Sibling Hub]]\n\
                 - [[plans/does-not-exist]]\n",
            ),
            (
                "Workspaces/Cortina Precision/plans/rollout.md",
                "# Rollout\n",
            ),
            (
                "Workspaces/Cortina Precision/notes/2026-08/research/recon.md",
                "# Recon\n",
            ),
            (
                "Workspaces/Cortina Precision/brand-proposal-sprint/README.md",
                "# Runbook\n",
            ),
            (
                "Workspaces/Cortina Precision/Sibling Hub.md",
                "# Sibling Hub\n",
            ),
            // Shares the `_Overview` stem so global-uniqueness tiers cannot
            // fire, and is NOT a component-wise ancestor of the source folder.
            ("Workspaces/Cortina/_Overview.md", "# Cortina\n"),
        ]);
        const LINKS_IN: usize = 5;

        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        // (a) Nothing vanishes between the parser and the counters. The seam
        //     that could: the `section_idx` bounds check below in this file,
        //     which incremented no counter and recorded nothing.
        assert_eq!(
            result.resolved_link_edges + result.unresolved_link_occurrences,
            LINKS_IN,
            "nw-344: a link that is neither resolved nor unresolved has been \
             SILENTLY DROPPED"
        );
        assert_eq!(result.resolved_link_edges, LINKS_IN - 1);
        assert_eq!(result.unresolved_link_occurrences, 1);

        // (b) The condition a per-tier test cannot see: a link that did NOT
        //     resolve must be REPORTABLE. Without this half, an absent guard
        //     and a passing guard are indistinguishable.
        let rows = store.broken_wikilinks().unwrap();
        assert!(
            rows.iter()
                .any(|r| r.wikilink_text == "plans/does-not-exist"
                    && r.current_target_uid.is_empty()),
            "nw-344: the unresolved link must appear in broken_wikilinks, got {rows:?}"
        );

        // The resolved four are edges, and the hub is not left at 1.
        let edges = store.note_wikilink_edges().unwrap();
        assert_eq!(
            edges.len(),
            LINKS_IN - 1,
            "nw-344: 1 edge against 5 links is the exact failure this pins"
        );
    }

    /// nw-344, the counterpart that keeps the conservation law honest under
    /// tier REORDERING (nw-343 changes exactly these tiers): the totals must
    /// hold regardless of which tier each link lands on, so this fixture is
    /// written so several tiers fire at once.
    ///
    /// `note_wikilink_edges` drops self-edges and returns one row per resolved
    /// CANDIDATE, and `broken_wikilinks` dedupes by (source note, link text) --
    /// so the fixture deliberately holds no self-links, no ambiguous targets
    /// and no repeated link text.
    #[test]
    fn conservation_holds_across_every_resolver_tier() {
        let (_dir, root) = make_vault(&[
            (
                "f/src.md",
                "# Src\n\n\
                 - [[sibling]]\n\
                 - [[hub]]\n\
                 - [[globally-unique]]\n\
                 - [[An Only Title]]\n\
                 - [[the-alias]]\n\
                 - [[deep/globally-unique]]\n\
                 - [[nowhere at all]]\n",
            ),
            ("hub.md", "# Root Hub\n"),
            ("f/sibling.md", "# Not The Same Title\n"),
            ("z/globally-unique.md", "# Unique Stem\n"),
            ("z/titled.md", "# An Only Title\n"),
            (
                "z/aliased.md",
                "---\naliases: [the-alias]\n---\n# Aliased\n",
            ),
        ]);
        const LINKS_IN: usize = 7;

        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.resolved_link_edges + result.unresolved_link_occurrences,
            LINKS_IN,
            "nw-344: conservation must survive any reordering of the tier ladder"
        );

        let edges = store.note_wikilink_edges().unwrap();
        let broken = store
            .broken_wikilinks()
            .unwrap()
            .into_iter()
            .filter(|r| r.current_target_uid.is_empty())
            .count();
        assert_eq!(
            edges.len() + broken,
            LINKS_IN,
            "nw-344: EDGES OUT PLUS BROKEN ROWS must equal LINKS IN"
        );
    }

    /// nw-343, the LOSS case: a path-qualified key whose basename is not
    /// globally unique matches NEITHER fallback branch (both require
    /// `uids.len() == 1`) and dies -- while the BARE form of the same link,
    /// from the same folder, resolves at 0.92 via the nearest-ancestor tier,
    /// which tolerates global ambiguity by design. Writing MORE of the path
    /// makes the link resolve LESS often. Not hypothetical: the reference vault
    /// holds 21 files named `_Overview.md`.
    #[test]
    fn a_path_qualified_key_re_enters_the_proximity_ladder() {
        let (_dir, root) = make_vault(&[
            ("Workspaces/Cortina/_Overview.md", "# Cortina — Overview\n"),
            ("Workspaces/Other/_Overview.md", "# Other — Overview\n"),
            (
                "Workspaces/Cortina/plans/astro.md",
                "# Astro\n\nUp: [[Cortina/_Overview]]\n",
            ),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.unresolved_link_occurrences, 0,
            "nw-343: `[[Cortina/_Overview]]` from Workspaces/Cortina/plans must not \
             be DEAD when the bare `[[_Overview]]` from the same folder resolves \
             at 0.92"
        );
        assert_eq!(result.resolved_link_edges, 1);

        let notes = store.list_notes(None).unwrap();
        let cortina = notes
            .iter()
            .find(|n| n.file_path.contains("Workspaces/Cortina/_Overview.md"))
            .map(|n| n.uid.clone())
            .unwrap();
        let edges = store.note_wikilink_edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(
            edges[0].1, cortina,
            "the nearest ancestor must win, not a global guess"
        );
    }

    /// nw-343, the CONFIDENCE case: a path-qualified key whose basename has a
    /// same-folder match must score the same-folder tier (0.95), not the global
    /// path-qualified fallback (0.85). Proximity must never DECREASE confidence
    /// -- the principle `ad946989` established one tier over.
    #[test]
    fn a_path_qualified_key_scores_the_tier_its_basename_earns() {
        let (_dir, root) = make_vault(&[
            ("f/x.md", "# X\n\nSee [[sub/target]].\n"),
            ("f/target.md", "# Alpha\n"),
            ("g/target.md", "# Beta\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let rows = store.broken_wikilinks().unwrap();
        let row = rows
            .iter()
            .find(|r| r.wikilink_text.eq_ignore_ascii_case("sub/target"))
            .expect("the path-qualified link must be present as a sub-1.0 row");
        assert!(
            (row.confidence - 0.95).abs() < 1e-6,
            "nw-343: same-folder basename evidence scores 0.95; the global \
             path-qualified fallback's 0.85 understates it (got {})",
            row.confidence
        );
    }

    /// nw-343: the re-entry must WIDEN the ladder, not start inventing matches.
    /// `a_path_qualified_link_to_nowhere_stays_unresolved` already pins the
    /// ABSENT target; this pins the AMBIGUOUS one, which is the case a careless
    /// re-entry breaks first. `target` exists twice, in two folders neither of
    /// which is the source's folder nor an ancestor of it -- so P2 (same
    /// folder), P3 (nearest ancestor) and P4 (global uniqueness) must all
    /// decline. Guessing here is nw-290.
    #[test]
    fn the_ladder_re_entry_declines_rather_than_guesses() {
        let (_dir, root) = make_vault(&[
            ("f/x.md", "# X\n\nSee [[sub/target]].\n"),
            ("g/target.md", "# Alpha\n"),
            ("h/target.md", "# Beta\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 0);
        assert_eq!(result.unresolved_link_occurrences, 1);
    }

    /// nw-342 end-to-end: the `\|` escape Obsidian REQUIRES inside a markdown
    /// table must resolve at the tier its bare stem earns. `resolve` normalises
    /// `\` to `/` (Windows path forms), so the unstripped escape produced the
    /// key `backlog/` -- routed straight into nw-343's path-qualified fallback
    /// and scored 0.85. One character of parsing; the count grows with table
    /// usage, not with vault size.
    #[test]
    fn an_escaped_pipe_link_in_a_table_resolves_at_the_same_folder_tier() {
        let (_dir, root) = make_vault(&[
            (
                "f/x.md",
                "# X\n\n| col |\n| --- |\n| [[Backlog\\|the backlog]] |\n",
            ),
            ("f/Backlog.md", "# Not The Same Title\n"),
            // A second `Backlog` elsewhere, so the same-folder tier (not an
            // exact unique match at 1.0) is what resolves it.
            ("g/Backlog.md", "# Another Backlog\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.unresolved_link_occurrences, 0);
        let rows = store.broken_wikilinks().unwrap();
        let row = rows
            .iter()
            .find(|r| r.wikilink_text.eq_ignore_ascii_case("backlog"))
            .unwrap_or_else(|| panic!("the target must be stored as `Backlog`, got {rows:?}"));
        assert!(
            (row.confidence - 0.95).abs() < 1e-6,
            "nw-342: the same-folder tier, not the path-qualified fallback (got {})",
            row.confidence
        );
    }

    /// nw-335: one raw NUL in one note aborted the ENTIRE Tantivy + trigram
    /// build via `list_all_sections`' `collect::<Result<Vec<_>, _>>`, leaving
    /// `docs=0` brain-wide while `brain status` reported a healthy graph. The
    /// canary at `read::string_is_corrupt` is a LadybugDB #678 detector whose
    /// stated premise is "note bodies ... none contain NUL"; a pasted NUL
    /// falsifies the premise, so the store blames engine corruption for a byte
    /// it recorded faithfully. The observed file carried its NUL at offset
    /// 47,354 -- past the 8 KiB window the reader's binary sniff looks at.
    #[test]
    fn a_nul_byte_in_one_note_does_not_kill_the_whole_index() {
        // The NUL must sit PAST the reader's 8 KiB binary-sniff window, or the
        // file is (correctly) refused as binary and never reaches the graph at
        // all -- which is a different, already-handled outcome. The reported
        // file carried its NUL at offset 47,354, and that is what makes it a
        // note the reader accepts and the store then refuses to read back.
        let mut dirty = String::from("# Dirty\n\n");
        dirty.push_str(&"filler line of ordinary vault prose.\n".repeat(400));
        dirty.push_str("before\u{0}after\n");
        assert!(dirty.len() > 8192, "the NUL must be past the sniff window");
        let (_dir, root) = make_vault(&[
            (
                "clean.md",
                "# Clean\n\nthe unique token loadbearing lives here.\n",
            ),
            ("dirty.md", dirty.as_str()),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.notes_count, 2,
            "both notes must reach the graph; skipped: {:?}",
            result.skipped
        );

        // The abort seam itself: one bad row must not empty the vector.
        let sections = store
            .list_all_sections()
            .expect("a NUL in one note body must not fail the whole section scan");
        assert!(
            sections
                .iter()
                .any(|s| s.text_content.contains("loadbearing")),
            "the CLEAN note's body must survive a sibling note's NUL"
        );

        // And the exact-match surface must still be alive brain-wide.
        let hits = store
            .regex_search("loadbearing", None, None, Some(100), Some(5_000))
            .unwrap();
        assert!(
            !hits.results.is_empty(),
            "nw-335: search must not go globally dark because one note holds a NUL"
        );

        // The poisoned note is not silently emptied either: the byte is dropped,
        // the text around it survives, and the note stays searchable.
        let dirty_hits = store
            .regex_search("beforeafter", None, None, Some(100), Some(5_000))
            .unwrap();
        assert!(
            !dirty_hits.results.is_empty(),
            "nw-335: sanitising the NUL must keep the rest of that note indexed"
        );
    }

    /// True when the current process bypasses filesystem permission bits.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// nw-287 (CRITICAL, data loss): a full refresh whose scan could not read
    /// the vault DIRECTORY must fail. It must not commit the stale-drop, and
    /// it must not report success. Confirmed 3x black-box: rc=0,
    /// "dropped 2 stale note(s), reindexed 0", and `brain search` then empty.
    #[cfg(unix)]
    #[test]
    fn refresh_of_an_unreadable_vault_directory_refuses_the_stale_drop() {
        use std::os::unix::fs::PermissionsExt;

        if running_as_root() {
            return;
        }

        let (_dir, root) = make_vault(&[
            ("f1.md", "# F1\n\ncontent one\n"),
            ("f2.md", "# F2\n\ncontent two\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");

        let first = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(
            first.index.notes_count, 2,
            "precondition: two notes indexed"
        );

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let observed = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        );
        // Restore BEFORE asserting so a failure still lets TempDir clean up.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        match observed {
            Err(_) => {}
            Ok(result) => panic!(
                "refresh reported SUCCESS on an unreadable vault directory: \
                 dropped {} stale note(s), reindexed {}. This is nw-287: the \
                 EACCES is swallowed in FilesystemReader::list_files and the \
                 empty scan is committed as a whole-vault deletion.",
                result.notes_deleted, result.index.notes_count
            ),
        }

        // The graph must be intact whether the refresh errored or not.
        assert_eq!(
            store.list_notes(None).unwrap().len(),
            2,
            "an unreadable vault directory must never delete indexed notes"
        );
    }

    /// nw-684: an unreadable `.brainignore` used to fall back to the default
    /// patterns, so a full refresh or `--since` refresh indexed exactly the
    /// notes the user excluded (QA: `chmod 000 .brainignore` + `brain refresh`
    /// made `secret.md` searchable). Both routes must fail before writing.
    #[cfg(unix)]
    #[test]
    fn unreadable_brainignore_fails_every_refresh_route_before_writing() {
        let (_dir, root) = make_vault(&[
            (".brainignore", "secret.md\n"),
            ("secret.md", "# Secret\n\ncredentials\n"),
            ("ok.md", "# Ok\n\npublic\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        let paths = |store: &GraphStore| -> Vec<String> {
            let mut paths: Vec<String> = store
                .list_notes(None)
                .unwrap()
                .into_iter()
                .map(|note| note.file_path)
                .collect();
            paths.sort();
            paths
        };
        index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]).unwrap();
        assert_eq!(paths(&store), vec!["ok.md".to_string()], "precondition");

        let Some(restore) =
            crate::brainignore::test_support::make_unreadable(&root.join(".brainignore"))
        else {
            return;
        };
        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let full =
            index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]);
        let incremental = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "default",
            "v",
            since,
            &[],
        );
        drop(restore);

        for (route, result) in [
            ("full refresh", full.map(|_| ())),
            ("--since refresh", incremental.map(|_| ())),
        ] {
            let message = format!("{:#}", result.expect_err(route));
            assert!(message.contains(".brainignore"), "{route}: {message}");
        }
        assert_eq!(
            paths(&store),
            vec!["ok.md".to_string()],
            "an unreadable .brainignore must neither expose secret.md nor drop ok.md"
        );

        // A dangling policy symlink also returns NotFound from read_to_string,
        // but its directory entry exists and must never select defaults.
        std::fs::remove_file(root.join(".brainignore")).unwrap();
        std::os::unix::fs::symlink("missing-policy", root.join(".brainignore")).unwrap();
        let full =
            index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]);
        let incremental = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "default",
            "v",
            since,
            &[],
        );
        for (route, result) in [
            ("full refresh/dangling symlink", full.map(|_| ())),
            ("--since refresh/dangling symlink", incremental.map(|_| ())),
        ] {
            let message = format!("{:#}", result.expect_err(route));
            assert!(message.contains(".brainignore"), "{route}: {message}");
        }
        assert_eq!(paths(&store), vec!["ok.md".to_string()]);

        // Counterweight: once readable again the refresh succeeds and the
        // exclusion still holds.
        std::fs::remove_file(root.join(".brainignore")).unwrap();
        std::fs::write(root.join(".brainignore"), "secret.md\n").unwrap();
        index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]).unwrap();
        assert_eq!(paths(&store), vec!["ok.md".to_string()]);
    }

    /// nw-684 review: a direct `brain add` refused over an invalid
    /// `.brainignore` must not leave an empty database behind -- the ignore
    /// set is loaded before the store is opened or created. Both the full
    /// and the `--since` route.
    #[test]
    fn refused_direct_add_over_an_invalid_brainignore_creates_no_database() {
        let (dir, root) = make_vault(&[(".brainignore", "foo{a,b\n"), ("ok.md", "# Ok\n")]);
        let full_db = dir.path().join("full.lbug");
        let full = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &full_db,
            "default",
            "v",
            &[],
        );
        let since_db = dir.path().join("since.lbug");
        let since = index_markdown_directory_since_with_ignore(
            &root,
            &since_db,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        );
        for (route, result, db) in [
            ("full", full.map(|_| ()), &full_db),
            ("--since", since.map(|_| ()), &since_db),
        ] {
            let message = format!("{:#}", result.expect_err(route));
            assert!(message.contains(".brainignore"), "{route}: {message}");
            assert!(
                !db.exists(),
                "{route}: refused add created {}",
                db.display()
            );
        }
    }

    /// Restores a directory's mode on drop, so a failing assertion cannot
    /// leave an unreadable directory behind for `TempDir` to trip over.
    #[cfg(unix)]
    struct RestoreMode(std::path::PathBuf);

    #[cfg(unix)]
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    #[cfg(unix)]
    fn lock_dir(dir: &Path) -> RestoreMode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
        RestoreMode(dir.to_path_buf())
    }

    /// nw-651: a vault subdirectory the walk cannot read is a `ReadError`
    /// row naming it — a coverage GAP, so derivation cannot be stamped
    /// Current — while the readable notes are still indexed. Before the fix
    /// the walk only logged it and the vault read as complete.
    #[cfg(unix)]
    #[test]
    fn full_vault_index_discloses_an_unreadable_subdirectory_as_a_gap() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\n")]);
        let _restore = lock_dir(&root.join("locked"));
        let store = GraphStore::in_memory().unwrap();
        let result = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &root.join("unused.lbug"),
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(result.index.notes_count, 1, "the readable note is indexed");
        let row = result
            .index
            .skipped
            .iter()
            .find(|s| s.path == "locked")
            .unwrap_or_else(|| panic!("no row for locked/: {:?}", result.index.skipped));
        assert_eq!(row.reason_code, SkipReasonCode::ReadError);
        assert!(crate::markdown_derivation::is_coverage_gap(row));
        assert!(
            row.reason.contains(".brainignore") && !row.reason.contains("[[repos]]"),
            "a vault must be offered the vault remedy: {}",
            row.reason
        );
    }

    /// nw-666: the startup drift walk reports the unreadable directory it
    /// could not enumerate and infers no deletion from it, so the watcher can
    /// disclose it on platforms whose subscription never fails on it.
    #[cfg(unix)]
    #[test]
    fn vault_startup_drift_reports_an_unreadable_subdirectory() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\n")]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let _restore = lock_dir(&root.join("locked"));
        let drift = vault_startup_drift(
            &store,
            &root,
            "default",
            &GlobSet::empty(),
            crate::index_limits::NoteLimits::default(),
        )
        .unwrap();
        assert_eq!(drift.unreadable.len(), 1);
        assert_eq!(drift.unreadable[0].path, "locked");
        assert!(drift.unreadable[0].detail.is_some());
        assert!(
            !drift.paths.contains(&root.join("locked/b.md")),
            "no deletion may be inferred: {:?}",
            drift.paths
        );
    }

    fn run_refresh(
        store: &GraphStore,
        root: &Path,
        paths: &[PathBuf],
        unwatchable: &[SkippedFile],
    ) -> Result<WatchedRefresh, anyhow::Error> {
        let lease =
            || -> Result<Option<Box<dyn crate::watcher::WatchMutationLease>>, anyhow::Error> {
                Ok(None)
            };
        refresh_watched_paths(
            store,
            root,
            "default",
            "v",
            paths,
            &GlobSet::empty(),
            crate::index_limits::NoteLimits::default(),
            unwatchable,
            &|| true,
            &lease,
        )
    }

    /// T-N666s1 fix list, item 2: the row names the directory that refuses
    /// search (the one to chmod), not the readable parent of the failing note.
    #[cfg(unix)]
    #[test]
    fn refresh_watched_paths_names_the_first_unsearchable_ancestor() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/sub/b.md", "# B\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let _restore = lock_dir(&root.join("locked"));
        run_refresh(&store, &root, &[root.join("locked/sub/b.md")], &[]).unwrap();
        let rows = load_skipped_notes_sidecar(&db_path).merged_skipped();
        let row = rows
            .iter()
            .find(|row| row.path == "locked" && row.reason_code == SkipReasonCode::ReadError)
            .unwrap_or_else(|| panic!("{rows:?}"));
        assert!(
            row.reason
                .starts_with("directory `locked` could not be searched"),
            "{}",
            row.reason
        );
        assert!(
            row.reason
                .contains("other changed notes in the batch were refreshed"),
            "{}",
            row.reason
        );
        assert!(
            row.reason
                .contains("`chmod -R u+rX locked` from the vault root"),
            "{}",
            row.reason
        );
        assert!(
            !row.reason.contains("nothing beneath it was indexed"),
            "{}",
            row.reason
        );
        assert!(
            !rows.iter().any(|row| row.path == "locked/sub"),
            "the readable-looking parent must not be named: {rows:?}"
        );
    }

    /// nw-666: the rendered watched-refresh rows. The vault-root row offers no
    /// `chmod` (a relative `.` would act on the current directory), a note is
    /// never called a directory, a non-permission error gets no `chmod`
    /// remedy, and no row claims nothing was indexed when the batch landed.
    #[test]
    fn watched_refresh_rows_name_the_path_kind_and_never_chmod_the_current_directory() {
        use crate::content_reader::{
            SkippedDir, UNREADABLE_WATCHED_NOTE_REASON, UNSEARCHABLE_WATCHED_DIR_REASON,
        };
        let render = |path: &str, reason: &str, detail: &str| {
            let row = crate::index::disclose_pruned_dir(
                SkippedDir {
                    path: path.to_string(),
                    reason: reason.to_string(),
                    matched_pattern: None,
                    detail: Some(detail.to_string()),
                },
                crate::index::SkipDirCaller::Vault,
            )
            .expect("a watched-refresh failure is always disclosed");
            assert_eq!(row.reason_code, SkipReasonCode::ReadError);
            assert_eq!(row.path, path);
            row.reason
        };

        let root = render(
            ".",
            UNSEARCHABLE_WATCHED_DIR_REASON,
            "Permission denied (os error 13); the vault root, or a directory above it, \
             refuses search",
        );
        assert!(
            root.starts_with("the vault root could not be reached"),
            "{root}"
        );
        assert!(!root.contains("chmod"), "{root}");
        assert!(!root.contains("directory `.`"), "{root}");

        let dir = render(
            "locked",
            UNSEARCHABLE_WATCHED_DIR_REASON,
            "Permission denied (os error 13)",
        );
        assert!(
            dir.starts_with("directory `locked` could not be searched"),
            "{dir}"
        );
        assert!(
            dir.contains("`chmod -R u+rX locked` from the vault root"),
            "{dir}"
        );
        assert!(
            dir.contains("other changed notes in the batch were refreshed"),
            "{dir}"
        );

        let note = render(
            "notes/x.md",
            UNREADABLE_WATCHED_NOTE_REASON,
            "Other: Input/output error (os error 5)",
        );
        assert!(
            note.starts_with("note `notes/x.md` could not be read"),
            "{note}"
        );
        assert!(note.contains("Input/output error"), "{note}");
        assert!(
            note.contains("other changed notes in the batch were refreshed"),
            "{note}"
        );
        assert!(!note.contains("chmod"), "{note}");
        assert!(!note.contains("directory"), "{note}");

        for text in [&root, &dir, &note] {
            assert!(!text.contains("nothing beneath it was indexed"), "{text}");
        }
    }

    /// T-N666s2 fix list, item 3: a parent that became a plain file (ENOTDIR)
    /// means the note path cannot exist, so it is a deletion like NotFound:
    /// the note is dropped, nothing is owed and no row blames the vault.
    #[cfg(unix)]
    #[test]
    fn refresh_watched_paths_infers_a_deletion_when_a_parent_became_a_file() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("dir/b.md", "# B\n")]);
        // The indexer binds the canonical root; on macOS tempdirs sit under a
        // /var symlink, so paths and uids must come from the canonical one.
        let root = root.canonicalize().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        // `dir` becomes a plain file: stat of `dir/b.md` fails with ENOTDIR.
        fs::remove_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir"), "not a directory").unwrap();
        let refresh = run_refresh(&store, &root, &[root.join("dir/b.md")], &[]).unwrap();
        assert!(refresh.not_landed.is_empty(), "{:?}", refresh.not_landed);
        let v_uid = vault_uid("default", &root.to_string_lossy());
        assert!(
            !store
                .list_notes(Some(&v_uid))
                .unwrap()
                .iter()
                .any(|note| note.file_path == "dir/b.md"),
            "the note cannot exist, so its deletion is inferred"
        );
        let rows = load_skipped_notes_sidecar(&db_path).merged_skipped();
        assert!(
            !rows
                .iter()
                .any(|row| row.path == "." || row.path.starts_with("dir")),
            "no row blames the vault or the path: {rows:?}"
        );
    }

    /// nw-0rmg: with the vault root moved away every note read `Absent`, so a
    /// watched batch inferred the deletion of the whole vault. A missing root
    /// is its own state, and the watched refresh refuses on it, while a
    /// missing component BELOW the root is still an absent note.
    #[test]
    fn exact_path_cache_reports_a_missing_vault_root_distinctly() {
        let (dir, root) = make_vault(&[("a.md", "# A\n"), ("dir/b.md", "# B\n")]);
        let root = root.canonicalize().unwrap();
        let mut cache = ExactPathCache::new();
        assert_eq!(
            cache.state(&root, Path::new("a.md")),
            ExactPathState::Present
        );
        assert_eq!(
            cache.state(&root, Path::new("gone.md")),
            ExactPathState::Absent
        );
        assert_eq!(
            cache.state(&root, Path::new("missing/b.md")),
            ExactPathState::Absent,
            "a missing inner directory is an absent note, not a missing root"
        );

        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid("default", &root.to_string_lossy());

        fs::rename(&root, dir.path().join("vault-moved")).unwrap();
        let mut cache = ExactPathCache::new();
        assert_eq!(
            cache.state(&root, Path::new("a.md")),
            ExactPathState::RootMissing
        );
        assert_eq!(
            cache.state(&root, Path::new("dir/b.md")),
            ExactPathState::RootMissing
        );
        assert_eq!(
            cache.state(&root, Path::new("")),
            ExactPathState::RootMissing
        );
        let error = run_refresh(&store, &root, &[root.join("a.md")], &[])
            .err()
            .expect("a watched refresh of a missing vault root must refuse");
        assert!(
            error
                .downcast_ref::<crate::watcher::VaultRootGone>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(
            store.list_notes(Some(&v_uid)).unwrap().len(),
            2,
            "no note may be deleted for a missing root"
        );

        // A plain file where the root was is as gone as no root at all.
        #[cfg(unix)]
        {
            fs::write(&root, "not a directory").unwrap();
            let mut cache = ExactPathCache::new();
            assert_eq!(
                cache.state(&root, Path::new("a.md")),
                ExactPathState::RootMissing
            );
        }
    }

    /// nw-0rmg: the cache lists each directory once. A root that
    /// moved after its listing was cached made a path in an uncached
    /// subdirectory (or a name the cached listing lacks) read `Absent`, so a
    /// watched batch deleted it. Absence is only trusted while the root is
    /// still a directory.
    #[test]
    fn exact_path_cache_reports_root_missing_after_the_root_moves() {
        let (dir, root) = make_vault(&[("a.md", "# A\n"), ("sub/b.md", "# B\n")]);
        let root = root.canonicalize().unwrap();
        let mut cache = ExactPathCache::new();
        assert_eq!(
            cache.state(&root, Path::new("a.md")),
            ExactPathState::Present
        );
        fs::rename(&root, dir.path().join("vault-moved")).unwrap();
        assert_eq!(
            cache.state(&root, Path::new("sub/b.md")),
            ExactPathState::RootMissing,
            "an uncached subdirectory of a moved root is not an absent note"
        );
        assert_eq!(
            cache.state(&root, Path::new("gone.md")),
            ExactPathState::RootMissing,
            "a name missing from the stale cached root listing is not an absent note"
        );
    }

    /// nw-0rmg: the root moves after the first path of a watched
    /// batch. The later paths must refuse the batch, not plan the deletion
    /// of notes the batch never saw gone.
    #[test]
    fn a_root_moved_mid_batch_refuses_instead_of_deleting_unvisited_notes() {
        let (dir, root) = make_vault(&[
            ("a.md", "# A\n"),
            ("sub/b.md", "# B\n"),
            ("sub/c.md", "# C\n"),
        ]);
        let root = root.canonicalize().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid("default", &root.to_string_lossy());
        let note_paths = || {
            let mut paths: Vec<String> = store
                .list_notes(Some(&v_uid))
                .unwrap()
                .into_iter()
                .map(|note| note.file_path)
                .collect();
            paths.sort();
            paths
        };
        let before = note_paths();
        assert_eq!(before.len(), 3, "{before:?}");

        let moved = dir.path().join("vault-moved");
        let _hook = AfterWatchedPathHook::install({
            let root = root.clone();
            move |visited| {
                if visited == 1 {
                    fs::rename(&root, &moved).unwrap();
                }
            }
        });
        let error = run_refresh(
            &store,
            &root,
            &[
                root.join("a.md"),
                root.join("sub/b.md"),
                root.join("sub/c.md"),
            ],
            &[],
        )
        .err()
        .expect("a root that moved mid-batch must refuse the batch");
        assert!(
            error
                .downcast_ref::<crate::watcher::VaultRootGone>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(
            note_paths(),
            before,
            "no note may be deleted because the root moved mid-batch"
        );
    }

    /// T-N666s2 fix list, item 3: the stat-error classifier. Kinds that prove
    /// the path cannot exist infer a deletion; permission and transient kinds
    /// retain the note and owe it.
    #[test]
    fn stat_error_classifier_separates_absent_paths_from_unknown_state() {
        use std::io::{Error, ErrorKind};
        let absent = [
            Error::from(ErrorKind::NotFound),
            Error::from(ErrorKind::NotADirectory),
            // `ErrorKind::FilesystemLoop` is not stable on the pinned
            // toolchain, so a symlink loop is built from its raw errno.
            Error::from_raw_os_error(libc::ELOOP),
        ];
        for error in &absent {
            assert!(stat_error_means_absent(error), "{error:?}");
        }
        let unknown = [
            Error::from(ErrorKind::PermissionDenied),
            Error::from(ErrorKind::Interrupted),
            Error::from(ErrorKind::TimedOut),
            Error::from(ErrorKind::Other),
            Error::from_raw_os_error(libc::EIO),
        ];
        for error in &unknown {
            assert!(!stat_error_means_absent(error), "{error:?}");
        }
    }

    /// T-N666s2 fix list, item 4: when the vault root (or a directory above
    /// it) refuses search, the row says so rather than offering a chmod of
    /// ".".
    #[cfg(unix)]
    #[test]
    fn first_unsearchable_ancestor_names_an_unsearchable_vault_root() {
        if running_as_root() {
            return;
        }
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("vault");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.md"), "# A\n").unwrap();
        let _restore = lock_dir(outer.path());
        let (dir, note) = first_unsearchable_ancestor(&root, Path::new("a.md"));
        assert_eq!(dir, ".");
        let note = note.expect("a note about the vault root");
        assert!(note.contains("vault root"), "{note}");
    }

    /// T-N666s1 fix list, item 4: when the watcher already disclosed the same
    /// directory as unwatchable, its more specific row survives.
    #[cfg(unix)]
    #[test]
    fn refresh_watched_paths_keeps_the_unwatchable_row_for_the_same_directory() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let _restore = lock_dir(&root.join("locked"));
        let unwatchable = unwatchable_dir_rows(
            &root,
            &GlobSet::empty(),
            &[(
                root.join("locked"),
                "Permission denied (os error 13)".into(),
            )],
        );
        run_refresh(&store, &root, &[root.join("locked/b.md")], &unwatchable).unwrap();
        let rows: Vec<_> = load_skipped_notes_sidecar(&db_path)
            .merged_skipped()
            .into_iter()
            .filter(|row| row.path == "locked")
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(
            rows[0].reason.contains("could not watch directory"),
            "the watcher's remedy must survive: {}",
            rows[0].reason
        );
    }

    /// nw-651 COUNTERWEIGHT: `.brainignore` wins. It is applied per note after
    /// the walk, so the walker still trips over a brainignored unreadable
    /// directory — but nothing in it would have been indexed, so it is not a
    /// gap and must not keep the vault from reading complete.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_brainignored_subdirectory_is_not_disclosed() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n"),
            (".brainignore", "locked/**\n"),
            ("locked/b.md", "# B\n"),
        ]);
        let _restore = lock_dir(&root.join("locked"));
        let store = GraphStore::in_memory().unwrap();
        let result = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &root.join("unused.lbug"),
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(result.index.notes_count, 1);
        assert!(
            result.index.skipped.is_empty(),
            "a brainignored unreadable dir is not a coverage gap: {:?}",
            result.index.skipped
        );
    }

    /// nw-651 RETENTION on the FULL vault index: `bulk_vault_reindex_write`
    /// replaces the whole vault, so a note under a directory that became
    /// unreadable never reached the new set and was cascade-deleted — nw-287's
    /// guard only covers an EMPTY scan. It must be kept while disclosed.
    #[cfg(unix)]
    #[test]
    fn full_vault_reindex_keeps_notes_under_an_unreadable_subdirectory() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\nsee [[a]]\n")]);
        let store = GraphStore::in_memory().unwrap();
        let full = |store: &GraphStore| {
            index_markdown_directory_with_store_and_deletion_count(
                store,
                &root,
                &root.join("unused.lbug"),
                "default",
                "v",
                &[],
            )
            .unwrap()
        };
        full(&store);
        assert_eq!(store.list_notes(None).unwrap().len(), 2, "precondition");

        let _restore = lock_dir(&root.join("locked"));
        let result = full(&store);
        assert!(
            result
                .index
                .skipped
                .iter()
                .any(|s| s.path == "locked" && s.reason_code == SkipReasonCode::ReadError),
            "the loss must be disclosed: {:?}",
            result.index.skipped
        );
        let kept: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|note| note.file_path)
            .collect();
        assert!(
            kept.iter().any(|path| path == "locked/b.md") && kept.iter().any(|p| p == "a.md"),
            "an unread note is not a deleted one: {kept:?}"
        );
        assert_eq!(result.notes_deleted, 0, "nothing was observed deleted");
    }

    /// nw-kqpx: a full refresh that hands off to the since route (an
    /// unreadable directory in an indexed vault) reported the SUM of each
    /// note's distinct tags as the vault's tag count, and lost the
    /// `.brainignore` rows the full route lists.
    #[cfg(unix)]
    #[test]
    fn full_refresh_with_an_unreadable_directory_reports_distinct_tags_and_keeps_ignore_rows() {
        if running_as_root() {
            eprintln!("skipped: running as root, so permission bits do not deny the walk");
            return;
        }
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\n#shared\n"),
            ("b.md", "# B\n\n#shared\n"),
            ("c.md", "# C\n\n#shared #other\n"),
            (".brainignore", "ignored/**\n"),
            ("ignored/ig.md", "# Ig\n\n#shared\n"),
            ("locked/l.md", "# L\n"),
        ]);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        let first = index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        assert_eq!(first.tags_count, 2, "precondition: the full route's count");

        let _restore = lock_dir(&root.join("locked"));
        let refreshed = index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        assert!(
            refreshed
                .skipped
                .iter()
                .any(|row| row.path == "locked" && row.reason_code == SkipReasonCode::ReadError),
            "precondition: the run took the unreadable-directory hand-off: {:?}",
            refreshed.skipped
        );
        assert_eq!(refreshed.tags_count, 2, "distinct tags, not a per-note sum");
        let is_ignore_row =
            |row: &SkippedFile| skip_excluded_by_request(row.reason_code, &row.reason);
        let ignored: Vec<&SkippedFile> = refreshed
            .skipped
            .iter()
            .filter(|row| is_ignore_row(row))
            .collect();
        assert_eq!(ignored.len(), 1, "{:?}", refreshed.skipped);
        assert_eq!(ignored[0].path, "ignored/ig.md");
        assert!(
            load_skipped_notes_sidecar(&db_path)
                .merged_skipped()
                .iter()
                .any(|row| row.path == "ignored/ig.md" && is_ignore_row(row)),
            "the sidecar keeps the ignore row"
        );
    }

    /// nw-666: one note the watcher cannot stat (its directory lost search
    /// permission) must not fail the whole batch. The readable note lands, the
    /// unreadable one stays indexed and is reported as not landed, and its
    /// directory is disclosed as a ReadError row.
    #[cfg(unix)]
    #[test]
    fn refresh_watched_paths_retains_a_note_under_an_unsearchable_directory_and_lands_the_rest() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\nsee [[a]]\n")]);
        // The indexer binds the canonical root; on macOS tempdirs sit under a
        // /var symlink, so paths and uids must come from the canonical one.
        let root = root.canonicalize().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid("default", &root.to_string_lossy());
        assert_eq!(
            store.list_notes(Some(&v_uid)).unwrap().len(),
            2,
            "precondition"
        );

        fs::write(root.join("a.md"), "# A\n\nEdited body text\n").unwrap();
        let _restore = lock_dir(&root.join("locked"));
        let lease =
            || -> Result<Option<Box<dyn crate::watcher::WatchMutationLease>>, anyhow::Error> {
                Ok(None)
            };
        let refresh = refresh_watched_paths(
            &store,
            &root,
            "default",
            "v",
            &[root.join("a.md"), root.join("locked/b.md")],
            &GlobSet::empty(),
            crate::index_limits::NoteLimits::default(),
            &[],
            &|| true,
            &lease,
        )
        .expect("an unstat-able note must not fail the batch");

        assert_eq!(refresh.not_landed, vec![root.join("locked/b.md")]);
        let notes = store.list_notes(Some(&v_uid)).unwrap();
        assert!(
            notes.iter().any(|note| note.file_path == "locked/b.md"),
            "the unreadable note stays indexed: {notes:?}"
        );
        let a_uid = note_uid(&v_uid, "a.md");
        let sections = store.list_sections_by_vault(&v_uid).unwrap();
        assert!(
            sections.iter().any(|section| section.note_uid == a_uid
                && section.text_content.contains("Edited body text")),
            "the readable note landed: {sections:?}"
        );
        let rows = load_skipped_notes_sidecar(&db_path).merged_skipped();
        assert!(
            rows.iter()
                .any(|row| row.path == "locked" && row.reason_code == SkipReasonCode::ReadError),
            "the directory is disclosed: {rows:?}"
        );
    }

    /// nw-bj7i (vault-02): an indexed note that is edited and then made
    /// unreadable failed the whole watched batch ("cannot safely rebuild
    /// wikilinks"), and the watcher with it. On the watch route it keeps its
    /// stored body, is disclosed and stays owed; the readable note lands.
    #[cfg(unix)]
    #[test]
    fn refresh_watched_paths_keeps_an_unreadable_indexed_note_owed_and_lands_the_rest() {
        if running_as_root() {
            eprintln!("skipped: running as root, so permission bits do not deny the read");
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("b.md", "# B\n\nOld b body\n")]);
        let root = root.canonicalize().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid("default", &root.to_string_lossy());

        fs::write(root.join("a.md"), "# A\n\nEdited a body\n").unwrap();
        fs::write(root.join("b.md"), "# B\n\nEdited b body\n").unwrap();
        let _restore = lock_dir(&root.join("b.md"));
        let refresh = run_refresh(&store, &root, &[root.join("a.md"), root.join("b.md")], &[])
            .expect("an unreadable indexed note must not fail the watched batch");

        assert_eq!(refresh.not_landed, vec![root.join("b.md")]);
        let sections = store.list_sections_by_vault(&v_uid).unwrap();
        let text_of = |path: &str| {
            let uid = note_uid(&v_uid, path);
            sections
                .iter()
                .filter(|section| section.note_uid == uid)
                .map(|section| section.text_content.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text_of("a.md").contains("Edited a body"), "{sections:?}");
        assert!(
            text_of("b.md").contains("Old b body") && !text_of("b.md").contains("Edited b body"),
            "the unreadable note keeps its stored body: {sections:?}"
        );
        let rows = load_skipped_notes_sidecar(&db_path).merged_skipped();
        let row = rows
            .iter()
            .find(|row| row.path == "b.md" && row.reason_code == SkipReasonCode::ReadError)
            .unwrap_or_else(|| panic!("{rows:?}"));
        assert!(
            row.reason.starts_with("note `b.md` could not be read"),
            "{}",
            row.reason
        );
        assert!(crate::markdown_derivation::is_coverage_gap(row));
    }

    /// nw-bj7i counterweight: off the watch route (no not-landed channel)
    /// an unreadable indexed changed note keeps today's refusal.
    #[cfg(unix)]
    #[test]
    fn since_refresh_still_refuses_an_unreadable_indexed_changed_note() {
        if running_as_root() {
            eprintln!("skipped: running as root, so permission bits do not deny the read");
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        fs::write(root.join("b.md"), "# B\n\nEdited\n").unwrap();
        let _restore = lock_dir(&root.join("b.md"));
        let error = index_markdown_directory_since(
            &root,
            &db_path,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
        )
        .err()
        .expect("the since route keeps its refusal");
        assert!(
            format!("{error:#}").contains("cannot safely rebuild wikilinks for indexed note b.md"),
            "{error:#}"
        );
    }

    /// nw-bj7i (vault-03): a directory named `*.md` went down the note path and
    /// failed the batch ("watched note is not a file"). It is a directory: the
    /// notes inside it are indexed, no note takes its name, and an indexed
    /// note replaced by such a directory is removed.
    #[test]
    fn refresh_watched_paths_treats_a_directory_named_md_as_a_directory() {
        let (_dir, root) = make_vault(&[("Home.md", "# Home\n"), ("x.md", "# X\n")]);
        let root = root.canonicalize().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid("default", &root.to_string_lossy());
        let indexed = |store: &GraphStore| -> Vec<String> {
            let mut paths: Vec<String> = store
                .list_notes(Some(&v_uid))
                .unwrap()
                .into_iter()
                .map(|note| note.file_path)
                .collect();
            paths.sort();
            paths
        };

        // Case 1: a new directory `Folder.md` beside an edited note.
        fs::create_dir(root.join("Folder.md")).unwrap();
        fs::write(root.join("Folder.md/inner.md"), "# Inner\n").unwrap();
        fs::write(root.join("Home.md"), "# Home\n\nkeyword-sameb\n").unwrap();
        run_refresh(
            &store,
            &root,
            &[root.join("Folder.md"), root.join("Home.md")],
            &[],
        )
        .expect("a directory named *.md must not fail the batch");
        assert_eq!(
            indexed(&store),
            vec!["Folder.md/inner.md", "Home.md", "x.md"],
            "the directory's note is indexed and no note is named Folder.md"
        );
        let home = note_uid(&v_uid, "Home.md");
        assert!(
            store
                .list_sections_by_vault(&v_uid)
                .unwrap()
                .iter()
                .any(|s| s.note_uid == home && s.text_content.contains("keyword-sameb")),
            "the edit beside it lands"
        );

        // Case 2: an indexed note replaced by a directory of the same name.
        fs::remove_file(root.join("x.md")).unwrap();
        fs::create_dir(root.join("x.md")).unwrap();
        run_refresh(&store, &root, &[root.join("x.md")], &[])
            .expect("a note replaced by a directory must not fail the batch");
        assert_eq!(indexed(&store), vec!["Folder.md/inner.md", "Home.md"]);
    }

    /// nw-bj7i (chaos-01): a note that links to an edited note is re-read as
    /// an affected source. When its directory became unreadable after the
    /// last full walk (a watcher batch does not walk), that read failed the
    /// batch. It is now kept as last indexed, like a note the walk could not
    /// read: the edit lands, the directory is disclosed as a coverage gap and
    /// the note stays owed.
    #[cfg(unix)]
    #[test]
    fn refresh_watched_paths_keeps_an_affected_source_under_a_newly_unreadable_directory() {
        if running_as_root() {
            eprintln!("skipped: running as root, so permission bits do not deny the read");
            return;
        }
        let (_dir, root) = make_vault(&[
            ("a/Alpha.md", "# Alpha\n\nsee [[Beta]]\n"),
            ("b/Beta.md", "# Beta\n\nold beta\n"),
        ]);
        let root = root.canonicalize().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid("default", &root.to_string_lossy());

        let _restore = lock_dir(&root.join("a"));
        fs::write(root.join("b/Beta.md"), "# Beta Renamed\n\nQQBETA1\n").unwrap();
        let refresh = run_refresh(&store, &root, &[root.join("b/Beta.md")], &[])
            .expect("an unreadable affected source must not fail the batch");

        let sections = store.list_sections_by_vault(&v_uid).unwrap();
        let beta = note_uid(&v_uid, "b/Beta.md");
        let alpha = note_uid(&v_uid, "a/Alpha.md");
        assert!(
            sections
                .iter()
                .any(|s| s.note_uid == beta && s.text_content.contains("QQBETA1")),
            "the edit lands: {sections:?}"
        );
        assert!(
            sections
                .iter()
                .any(|s| s.note_uid == alpha && s.text_content.contains("see [[Beta]]")),
            "the affected source keeps its stored body: {sections:?}"
        );
        assert_eq!(refresh.not_landed, vec![root.join("a/Alpha.md")]);
        let rows = load_skipped_notes_sidecar(&db_path).merged_skipped();
        let row = rows
            .iter()
            .find(|row| row.path == "a" && row.reason_code == SkipReasonCode::ReadError)
            .unwrap_or_else(|| panic!("the directory is disclosed: {rows:?}"));
        assert!(
            crate::markdown_derivation::is_coverage_gap(row),
            "derivation must not read current: {row:?}"
        );
    }

    /// nw-651 on the `--since` route (RefreshVaultSince / the watcher's
    /// refresh): the row is disclosed there too, and — because a deletion
    /// must be OBSERVED, never inferred from silence (nw-287) — notes already
    /// indexed under the now-unreadable directory are kept, matching nw-653's
    /// startup drift, instead of being deleted as "no longer on disk".
    #[cfg(unix)]
    #[test]
    fn since_refresh_discloses_an_unreadable_subdirectory_and_keeps_its_notes() {
        if running_as_root() {
            return;
        }
        // `b` LINKS to `a`: rewriting `a` puts `b` in the affected-source
        // closure, whose source cannot be read — that must not abort the run.
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\nsee [[a]]\n")]);
        let store = GraphStore::in_memory().unwrap();
        index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &root.join("unused.lbug"),
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(store.list_notes(None).unwrap().len(), 2, "precondition");

        let _restore = lock_dir(&root.join("locked"));
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        )
        .unwrap();
        assert!(
            result
                .skipped
                .iter()
                .any(|s| s.path == "locked" && s.reason_code == SkipReasonCode::ReadError),
            "the since route must disclose it: {:?}",
            result.skipped
        );
        // `notes_deleted` also counts rewritten notes, so assert the graph.
        let kept: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|note| note.file_path)
            .collect();
        assert!(
            kept.iter().any(|path| path == "locked/b.md"),
            "an unread note is not a deleted one: {kept:?}"
        );
    }

    /// nw-651 review: the `--since` / watcher route MERGES its skip rows into
    /// the sidecar, dropping old rows only for touched NOTE paths — so a
    /// `locked` directory row outlived the fix of its permissions until the
    /// next full index, and `brain status` kept reporting it. The walk sees
    /// the whole vault on every refresh, so a directory row it no longer
    /// produces is dropped; one it still produces stays exactly once. The
    /// directory never enters `unindexable_mtimes` (a NOTE map).
    #[cfg(unix)]
    #[test]
    fn since_refresh_clears_the_row_of_a_directory_readable_again() {
        if running_as_root() {
            return;
        }
        let (_dir, root) = make_vault(&[("a.md", "# A\n"), ("locked/b.md", "# B\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db, "default", "v").unwrap();
        let since = || {
            index_markdown_directory_since(
                &root,
                &db,
                "default",
                "v",
                std::time::SystemTime::UNIX_EPOCH,
            )
            .unwrap()
        };
        let locked_rows = || {
            load_skipped_notes_sidecar(&db)
                .merged_skipped()
                .iter()
                .filter(|row| row.path == "locked")
                .count()
        };

        let restore = lock_dir(&root.join("locked"));
        since();
        since();
        assert_eq!(locked_rows(), 1, "still locked: disclosed once");
        let recorded = load_skipped_notes_sidecar(&db).unindexable_mtimes;
        assert!(
            !recorded.keys().any(|path| path.ends_with("locked")),
            "a directory is not an unindexable note: {recorded:?}"
        );
        drop(restore);

        since();
        let sidecar = load_skipped_notes_sidecar(&db);
        assert_eq!(locked_rows(), 0, "readable again: {:?}", sidecar.skipped);
        assert!(
            !sidecar
                .unindexable_mtimes
                .keys()
                .any(|path| path.ends_with("locked")),
            "a directory is not an unindexable note: {:?}",
            sidecar.unindexable_mtimes
        );
    }

    /// nw-585: a note whose YAML frontmatter will not parse used to index as
    /// `frontmatter: {}` with nothing but a tracing warning -- `brain add`
    /// exit 0, `brain status` silent, its tags simply gone. The note BODY is
    /// still indexed (content retained, the nw-651 direction), but the loss
    /// is now disclosed in the sidecar and `brain status`, under its own
    /// reason and outside the skipped-note count: the note was not skipped,
    /// and counting it would mark the vault's coverage degraded.
    #[test]
    fn unparsable_frontmatter_is_indexed_and_disclosed_until_fixed() {
        const BROKEN: &str = "---\ntags: [broken\n---\n# Broken\n\nbody words here\n";
        let (_dir, root) = make_vault(&[
            ("Broken.md", BROKEN),
            ("Ok.md", "---\ntags: [ok]\n---\n# Ok\n\nfine\n"),
        ]);
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        let result = index_markdown_directory(&root, &db, "default", "v").unwrap();
        assert!(
            result.skipped.is_empty(),
            "the note was indexed, so vault coverage is not degraded: {:?}",
            result.skipped
        );
        // The per-run result says so too (`brain add` printed a clean run).
        let paths: Vec<&str> = result
            .frontmatter_unparsed
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        assert_eq!(paths, ["Broken.md"], "per-run disclosure");
        let status = || skipped_notes_status_json(Some(&db)).0;
        let disclosed = status();
        assert_eq!(
            disclosed["frontmatter_unparsed"],
            serde_json::json!(1),
            "{disclosed}"
        );
        let row = &disclosed["frontmatter_unparsed_notes"][0];
        assert!(
            row["path"].as_str().unwrap().ends_with("Broken.md"),
            "{disclosed}"
        );
        assert!(
            row["reason"]
                .as_str()
                .unwrap()
                .starts_with(FRONTMATTER_UNPARSED_REASON),
            "{disclosed}"
        );
        assert_eq!(
            disclosed["count"],
            serde_json::json!(0),
            "not a skipped note"
        );
        {
            let store = GraphStore::open_or_create(&db).unwrap();
            let titles: Vec<String> = store
                .list_notes(None)
                .unwrap()
                .into_iter()
                .map(|note| note.title)
                .collect();
            assert!(
                titles.iter().any(|t| t == "Broken"),
                "body kept: {titles:?}"
            );
            // COUNTERWEIGHT: the sibling's valid frontmatter still indexes.
            let tags: Vec<String> = store
                .list_tags(None)
                .unwrap()
                .into_iter()
                .map(|tag| tag.name)
                .collect();
            assert!(tags.iter().any(|t| t == "ok"), "{tags:?}");
        }

        // Fixed on the --since route: the row clears.
        fs::write(
            root.join("Broken.md"),
            "---\ntags: [fixed]\n---\n# Broken\n",
        )
        .unwrap();
        index_markdown_directory_since(
            &root,
            &db,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        assert_eq!(
            status()["frontmatter_unparsed"],
            serde_json::json!(0),
            "{}",
            status()
        );

        // Broken on the --since route: disclosed there too.
        fs::write(root.join("Ok.md"), BROKEN).unwrap();
        let since = index_markdown_directory_since(
            &root,
            &db,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        let paths: Vec<&str> = since
            .frontmatter_unparsed
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        assert_eq!(paths, ["Ok.md"], "per-run disclosure on --since");
        let summary = frontmatter_unparsed_summary(&since.frontmatter_unparsed).unwrap_or_default();
        assert!(
            summary.contains("Notes indexed without frontmatter (unparsable YAML): 1")
                && summary.contains("Ok.md - frontmatter could not be parsed"),
            "{summary}"
        );
        let disclosed = status();
        assert_eq!(
            disclosed["frontmatter_unparsed"],
            serde_json::json!(1),
            "{disclosed}"
        );
        assert!(
            disclosed["frontmatter_unparsed_notes"][0]["path"]
                .as_str()
                .unwrap()
                .ends_with("Ok.md"),
            "{disclosed}"
        );

        // Deleted: the row goes with the note.
        fs::remove_file(root.join("Ok.md")).unwrap();
        index_markdown_directory_since(
            &root,
            &db,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        assert_eq!(
            status()["frontmatter_unparsed"],
            serde_json::json!(0),
            "{}",
            status()
        );
    }

    /// nw-585: `brain refresh` (both routes) and the daemon's `brain add`
    /// print this shared summary, so it carries the per-run disclosure.
    #[test]
    fn refresh_summary_lists_notes_indexed_without_frontmatter() {
        let (_dir, root) = make_vault(&[
            ("Broken.md", "---\ntags: [x\n---\n# Broken\n"),
            ("Ok.md", "# Ok\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let result = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &root.join("unused.lbug"),
            "default",
            "v",
            &[],
        )
        .unwrap();
        let summary = format_markdown_refresh_summary(&result);
        assert!(
            summary.contains("Notes indexed without frontmatter (unparsable YAML): 1")
                && summary.contains("Broken.md - frontmatter could not be parsed"),
            "{summary}"
        );
        // COUNTERWEIGHT: not reported as a coverage gap.
        assert!(!summary.contains("Coverage DEGRADED"), "{summary}");
    }

    /// nw-585: the sidecar is rewritten by many writers (watcher debt, code
    /// stamps, vault removal). One that rebuilt it without carrying the
    /// frontmatter disclosure would silently drop it; removing the vault must
    /// drop it.
    #[test]
    fn frontmatter_disclosure_survives_other_sidecar_writers_and_leaves_with_its_vault() {
        let (_dir, root) = make_vault(&[("Broken.md", "---\ntags: [x\n---\n# Broken\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db, "default", "v").unwrap();
        let count = || skipped_notes_status_json(Some(&db)).0["frontmatter_unparsed"].clone();
        assert_eq!(count(), serde_json::json!(1));
        record_code_unindexable_stamps(&db, &[], &[(root.join("x.rs"), "1:1".to_string())]);
        record_vault_link_debt(Some(&db), &root, &[root.join("Broken.md")], "boom", false);
        assert_eq!(count(), serde_json::json!(1), "other writers keep it");
        // Callers pass the registered (canonical) root, as the index keys it.
        forget_vault_skipped_notes(&db, &std::fs::canonicalize(&root).unwrap());
        assert_eq!(count(), serde_json::json!(0), "a removed vault's rows go");
    }

    /// nw-287, the case `list_files` alone cannot catch: an UNMOUNTED volume
    /// presents as an empty-but-readable directory. A total-replacement
    /// refresh must not read "I saw no files" as "every file was deleted".
    #[test]
    fn refresh_that_scans_zero_notes_refuses_to_empty_a_populated_vault() {
        let (_dir, root) = make_vault(&[
            ("f1.md", "# F1\n\ncontent one\n"),
            ("f2.md", "# F2\n\ncontent two\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();

        // Simulate the mount going away: the directory is readable and empty.
        std::fs::remove_file(root.join("f1.md")).unwrap();
        std::fs::remove_file(root.join("f2.md")).unwrap();

        let observed = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        );
        assert!(
            observed.is_err(),
            "an empty scan over a vault that held notes must fail closed, not \
             commit a whole-vault deletion (nw-287)"
        );
        assert_eq!(
            store.list_notes(None).unwrap().len(),
            2,
            "the previously indexed notes must survive the refusal"
        );
    }

    /// nw-287's guard turns on "are there notes indexed?", and nw-335 made
    /// that question answerable INCOMPLETELY: the scan now skips a row it
    /// cannot decode and says so only in a log line. A vault whose rows are all
    /// undecodable therefore reads as "nothing is indexed", the guard stands
    /// down, and the refresh deletes the vault it was unable to read — the
    /// exact data loss nw-287 exists to prevent, reached through the success
    /// arm instead of the empty one. A count that could not be taken in full is
    /// not a count of zero.
    #[test]
    fn refresh_refuses_when_the_indexed_note_count_could_not_be_read_in_full() {
        let (_dir, root) = make_vault(&[("f1.md", "# F1\n\ncontent one\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();

        // Replace the indexed row with one the reader cannot decode, so the
        // vault holds exactly one note and the scan can see none of it.
        let v_uid = store
            .list_vaults(None)
            .unwrap()
            .into_iter()
            .next()
            .expect("the index created a vault")
            .uid;
        for note in store.list_notes(None).unwrap() {
            store.delete_note_cascade(&note.uid).unwrap();
        }
        store
            .insert_note(&nestweaver_schema::Note {
                uid: format!("note:{v_uid}:poisoned"),
                vault_uid: v_uid.clone(),
                file_path: "f1.md".to_string(),
                title: "Poi\u{0}soned".to_string(),
                note_kind: nestweaver_schema::NoteKind::General,
                word_count: 1,
                content_hash: "h".to_string(),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        assert!(
            store.list_notes(None).unwrap().is_empty(),
            "precondition: the scan reads this vault as empty ..."
        );
        assert_eq!(
            store.count_notes().unwrap(),
            1,
            "... even though the vault holds exactly one note"
        );

        // The mount goes away.
        std::fs::remove_file(root.join("f1.md")).unwrap();

        let observed = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        );
        let Err(error) = observed else {
            panic!(
                "an empty scan over a vault whose note count could not be read \
                 must fail closed, not commit a whole-vault deletion"
            );
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("could not be read in full"),
            "the refusal must name WHY the count is not trustworthy, so an \
             operator can repair it rather than retry: {message}"
        );
        assert_eq!(
            store.count_notes().unwrap(),
            1,
            "the row the reader could not decode must survive the refusal"
        );
    }

    /// The counterpart that keeps the empty-scan guard from becoming a wall: a
    /// vault that was ALREADY empty must still refresh cleanly, and so must a
    /// vault being indexed for the first time.
    #[test]
    fn refresh_of_a_genuinely_empty_vault_still_succeeds() {
        let (_dir, root) = make_vault(&[]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");

        let first = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .expect("first index of an empty vault is not a deletion");
        assert_eq!(first.index.notes_count, 0);

        let second = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .expect("re-refreshing an already-empty vault deletes nothing");
        assert_eq!(second.index.notes_count, 0);
        assert_eq!(second.notes_deleted, 0);
    }

    /// nw-290: a note that falls back to a BARE title must not capture another
    /// workspace's unqualified basename link. `Workspaces/NW/Backlog.md` has no
    /// `# ` heading, so its title is the bare word "Backlog" and it is the
    /// unique global title match — which today short-circuits above every
    /// filename tier, at confidence 1.0.
    #[test]
    fn a_bare_title_does_not_steal_a_sibling_filename_link() {
        let (_dir, root) = make_vault(&[
            (
                "Workspaces/Cortina/_Overview.md",
                "# Cortina — Overview\n\n- [[Backlog]] — execution backlog\n",
            ),
            (
                "Workspaces/Cortina/Backlog.md",
                "# Cortina — Backlog\n\nbody\n",
            ),
            // No `# ` heading: title falls back to the bare stem "Backlog".
            ("Workspaces/NW/Backlog.md", "some body, no heading\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);

        let notes = store.list_notes(None).unwrap();
        let uid_of = |frag: &str| {
            notes
                .iter()
                .find(|n| n.file_path.contains(frag))
                .map(|n| n.uid.clone())
                .unwrap()
        };
        let edges = store.note_wikilink_edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].0, uid_of("Workspaces/Cortina/_Overview.md"));
        assert_eq!(
            edges[0].1,
            uid_of("Workspaces/Cortina/Backlog.md"),
            "nw-290: the sibling FILENAME must win; a bare title in another \
             workspace must not capture the link"
        );
    }

    /// nw-290, second half: when a title match is the surviving evidence AND
    /// files with that stem exist, it must not claim confidence 1.0 — that is
    /// the band `broken_wikilinks` is defined to ignore (read.rs `WHERE
    /// r.confidence < 1.0`), so a wrong-but-confident edge is unreportable.
    #[test]
    fn a_title_match_competing_with_filenames_never_scores_full_confidence() {
        let (_dir, root) = make_vault(&[
            ("logs/day.md", "# Day\n\nSee [[Backlog]].\n"),
            ("Workspaces/NW/Backlog.md", "no heading here\n"),
            ("Workspaces/Orbit/Backlog.md", "# Orbit — Backlog\n"),
        ]);
        let (_result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let suspect = store.broken_wikilinks().unwrap();
        let row = suspect
            .iter()
            .find(|r| r.wikilink_text.eq_ignore_ascii_case("Backlog"))
            .expect(
                "nw-290: a 1-of-2 filename guess must be visible to broken-links; \
                 today it resolves at 1.0 and never appears here",
            );
        assert!(row.confidence < 1.0, "got {}", row.confidence);
    }

    /// nw-306: `**Up:** [[_Overview]]` from a subfolder must resolve to the
    /// nearest ancestor's `_Overview.md`. Today the only directory tier is
    /// exact-folder equality, and the global-stem tier requires vault-wide
    /// uniqueness, so 38 real hub links are reported broken.
    #[test]
    fn an_unqualified_basename_resolves_to_the_nearest_ancestor() {
        let (_dir, root) = make_vault(&[
            ("Workspaces/Cortina/_Overview.md", "# Cortina — Overview\n"),
            ("Workspaces/Orbit/_Overview.md", "# Orbit — Overview\n"),
            (
                "Workspaces/Cortina/plans/astro-homepage.md",
                "# Astro Homepage\n\n**Up:** [[_Overview]]\n",
            ),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.unresolved_link_occurrences, 0,
            "nw-306: a hub `Up:` link one directory down must not read as broken"
        );
        assert_eq!(result.resolved_link_edges, 1);

        let notes = store.list_notes(None).unwrap();
        let uid_of = |frag: &str| {
            notes
                .iter()
                .find(|n| n.file_path.contains(frag))
                .map(|n| n.uid.clone())
                .unwrap()
        };
        let edges = store.note_wikilink_edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(
            edges[0].1,
            uid_of("Workspaces/Cortina/_Overview.md"),
            "the NEAREST ancestor wins; Orbit's identically-named hub must not"
        );
    }

    /// The guard that keeps the nw-306 tier from becoming nw-290: an ancestor
    /// tier must not fire when NO candidate is an ancestor. Companion to the
    /// existing `ambiguous_global_stem_stays_unresolved`.
    #[test]
    fn the_ancestor_tier_does_not_fire_for_unrelated_directories() {
        let (_dir, root) = make_vault(&[
            ("logs/daily.md", "# Daily\n\nSee [[target]].\n"),
            ("f/target.md", "# Alpha\n"),
            ("g/target.md", "# Beta\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 0);
        assert_eq!(
            result.unresolved_link_occurrences, 1,
            "no candidate is an ancestor of logs/, so the resolver must still decline"
        );
    }

    /// nw-306, the depth tie-break: two ancestors both carry the stem, so the
    /// DEEPEST must win. A prefix comparison that stopped at "is an ancestor"
    /// would be ambiguous here and decline.
    #[test]
    fn the_nearest_ancestor_wins_over_a_shallower_one() {
        let (_dir, root) = make_vault(&[
            ("_Overview.md", "# Vault Root Overview\n"),
            ("Workspaces/Cortina/_Overview.md", "# Cortina — Overview\n"),
            (
                "Workspaces/Cortina/plans/astro.md",
                "# Astro\n\n**Up:** [[_Overview]]\n",
            ),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
        assert_eq!(result.unresolved_link_occurrences, 0);

        let notes = store.list_notes(None).unwrap();
        let cortina = notes
            .iter()
            .find(|n| n.file_path.contains("Workspaces/Cortina/_Overview.md"))
            .map(|n| n.uid.clone())
            .unwrap();
        let edges = store.note_wikilink_edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(
            edges[0].1, cortina,
            "the nearest ancestor must beat the vault-root one"
        );
    }

    /// nw-298 / F-VAULT-5: a string present ONLY in YAML frontmatter is
    /// invisible to `regex_search` / `count_patterns` while `brain_search`
    /// finds it. Two query surfaces over one database must not disagree about
    /// whether a string exists.
    #[test]
    fn regex_search_sees_frontmatter_only_text() {
        let (_dir, root) = make_vault(&[(
            "Backlog.md",
            "---\nitems:\n  - id: nw-231\n    note: 'saves-and-exits on device'\n---\n             # Backlog\n\nBody text only.\n",
        )]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let hits = store
            .regex_search("saves-and-exits", None, None, Some(100), Some(5_000))
            .unwrap();
        assert!(
            !hits.results.is_empty(),
            "frontmatter text must be reachable from the exact-match surface; \
             brain_search finds it and regex_search reports posting_hits: 0"
        );

        let counts = store
            .count_patterns(&["nw-231".to_string()], None, None)
            .unwrap();
        assert_eq!(
            counts[0].files_matched, 1,
            "count_patterns must not report a confident zero for text that is present"
        );
    }

    /// nw-298, the half that makes the visibility UNSTABLE rather than merely
    /// asymmetric: a YAML-shaped pattern must match too. Indexing the stored
    /// `Note.frontmatter` JSON column would satisfy the bare-token test above
    /// and still fail this one.
    #[test]
    fn regex_search_matches_yaml_shaped_frontmatter_patterns() {
        let (_dir, root) = make_vault(&[(
            "Backlog.md",
            "---\nid: nw-231\nstatus: ready\n---\n# Backlog\n\nBody.\n",
        )]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let hits = store
            .regex_search(r"(?m)^status: ready$", None, None, Some(100), Some(5_000))
            .unwrap();
        assert!(
            !hits.results.is_empty(),
            "the RAW frontmatter text must be indexed, not the JSON re-encoding \
             — a YAML-shaped regex is exactly what the vault's own backlog \
             queries look like (nw-298)"
        );
    }

    #[test]
    fn indexes_simple_vault() {
        let (_dir, root) = make_vault(&[
            ("intro.md", "# Intro\n\nHello world.\n"),
            ("notes/two.md", "# Note Two\n\nbody\n"),
        ]);

        let (result, store) =
            index_markdown_directory_in_memory(&root, "default", "test-vault").unwrap();
        assert_eq!(result.notes_count, 2);
        // Two H1s, two body sections.
        assert_eq!(result.headings_count, 2);
        assert_eq!(result.sections_count, 2);
        assert_eq!(result.tags_count, 0);
        assert_eq!(result.resolved_link_edges, 0);
        assert!(result.skipped.is_empty());

        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 2);
        let titles: Vec<_> = notes.iter().map(|n| n.title.as_str()).collect();
        assert!(titles.contains(&"Intro"));
        assert!(titles.contains(&"Note Two"));

        // Verify outline round-trip for one note.
        let intro = notes.iter().find(|n| n.title == "Intro").unwrap();
        let headings = store.headings_in_note(&intro.uid).unwrap();
        assert_eq!(headings.len(), 1);
        assert_eq!(headings[0].text, "Intro");
        let sections = store.sections_in_note(&intro.uid).unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(
            sections[0].heading_uid.as_deref(),
            Some(headings[0].uid.as_str())
        );
    }

    #[test]
    fn h1_mixed_with_inline_code_is_stored_as_heading_text() {
        let src =
            "# Overview `_meta.continuation` has `has_more: true` with `cursor: null`\n\nBody.\n";
        let (_dir, root) = make_vault(&[("overview.md", src)]);
        let (_result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1);
        let headings = store.headings_in_note(&notes[0].uid).unwrap();
        let expected = "Overview _meta.continuation has has_more: true with cursor: null";
        assert_eq!(headings[0].text, expected);
        assert_eq!(notes[0].title, headings[0].text);
    }

    #[test]
    fn indexes_nested_headings_and_parent_edges() {
        let src = "\
# Top
top body

## Sub A
sub a body

## Sub B
sub b body
";
        let (_dir, root) = make_vault(&[("nested.md", src)]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.headings_count, 3);
        // 3 sections: Top, Sub A, Sub B.
        assert_eq!(result.sections_count, 3);

        let notes = store.list_notes(None).unwrap();
        let h = store.headings_in_note(&notes[0].uid).unwrap();
        assert_eq!(h[0].level, 1);
        assert_eq!(h[1].level, 2);
        assert_eq!(h[2].level, 2);
    }

    #[test]
    fn skips_obsidian_directory() {
        let (_dir, root) = make_vault(&[
            ("real.md", "# Real\n"),
            (".obsidian/workspace.json", "should-not-be-indexed"),
            (".obsidian/notes/leaked.md", "# Leaked\n"),
        ]);

        let (result, _) = index_markdown_directory_in_memory(&root, "default", "x").unwrap();
        assert_eq!(result.notes_count, 1, "only real.md should be indexed");
        // nw-436 review, FIX 2: `.obsidian` is present in EVERY Obsidian vault.
        // Now that the vault drain (nw-436) is wired, disclosing it would
        // degrade `coverage_status` on literally every vault forever — a gate
        // that always fires carries no information, exactly the failure
        // `index::UNDISCLOSED_PRUNES`'s doc comment explains for `.git`. It is
        // Obsidian's own app config, never notes, by construction, so it earns
        // the same carve-out `.git` does rather than a vault-unaware remedy.
        assert!(
            result.skipped.is_empty(),
            "`.obsidian` must be pruned SILENTLY, not reported as degraded \
             coverage on every vault: {:?}",
            result.skipped
        );
    }

    #[test]
    fn skips_non_markdown_files() {
        let (_dir, root) = make_vault(&[
            ("note.md", "# Note\n"),
            ("img.png", "fake-binary"),
            ("data.json", "{}"),
        ]);

        let (result, _) = index_markdown_directory_in_memory(&root, "default", "x").unwrap();
        assert_eq!(result.notes_count, 1);
    }

    #[test]
    fn dot_claude_notes_are_indexed_not_silently_dropped() {
        // nw-436. `FilesystemReader::list_files()` used to prune EVERY caller
        // by `crate::index::SKIP_DIRS` (the CODE blocklist, which includes
        // `.claude`/`.superpowers`) regardless of who was calling it. A vault's
        // `.claude/skills/*.md` are notes the user wrote, not tooling config —
        // unlike a code repo, where skipping `.claude` is defensible — and
        // `index_md.rs` already maintains its OWN, smaller `SKIP_DIRS` that
        // does not name either directory, for exactly that reason. Before the
        // fix this reported `notes_count: 0` with an EMPTY `skipped` list: the
        // file was in neither the graph nor the disclosure.
        let (_dir, root) = make_vault(&[(
            ".claude/skills/nestweaver-debug/SKILL.md",
            "# Debug errors using NestWeaver's code+notes graph\n",
        )]);

        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.notes_count, 1,
            ".claude/**/*.md must be indexed in a vault, not silently dropped: skipped={:?}",
            result.skipped
        );
        assert!(
            result.skipped.is_empty(),
            "it must be INDEXED, not merely disclosed as skipped: {:?}",
            result.skipped
        );
        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].title,
            "Debug errors using NestWeaver's code+notes graph"
        );
    }

    #[test]
    fn a_vault_skip_dir_prune_reaches_the_markdown_index_result_not_only_the_recorder() {
        // nw-436/nw-196, the vault-side twin of nw-387. `FilesystemReader::
        // skipped_dirs()` was already populated correctly for every caller,
        // but `index_into_store_with_write_gate` (the vault indexer) never
        // drained it into `MarkdownIndexResult::skipped` — so a directory the
        // vault's OWN skip list prunes (`node_modules` is in both lists)
        // vanished from the vault with `notes_count` simply lower and NOTHING
        // in `result.skipped` to say why. Per nw-387's own methodology note,
        // this asserts on `MarkdownIndexResult`, the surface nw-436 was filed
        // against, not on the recorder directly.
        let (_dir, root) = make_vault(&[
            ("real.md", "# Real\n"),
            ("node_modules/leaked/README.md", "# Should not count\n"),
        ]);

        let (result, _store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.notes_count, 1, "only real.md should be indexed");
        let row = result
            .skipped
            .iter()
            .find(|sf| sf.path == "node_modules")
            .unwrap_or_else(|| panic!("pruned directory must be disclosed: {:?}", result.skipped));
        // nw-436 review, FIX 2: `[[repos]] unskip` is a `RepoConfig` field with
        // no vault equivalent, so a vault's remedy must not tell the operator
        // to use it as if it worked — that was a fresh nw-334 instance (a
        // remedy nobody can execute) introduced by sharing `disclose_pruned_dir`
        // with the vault caller without adapting its generic-branch message.
        assert!(
            !row.reason.contains("re-admit it with `[[repos]] unskip`"),
            "a vault has no [[repos]] unskip surface to re-admit anything with: {row:?}"
        );
        // The remedy must instead be something the operator can actually do
        // (rename the directory), and it should orient them at the vault's
        // real indexing config surface (`.brainignore`).
        assert!(
            row.reason.contains("Rename the directory") && row.reason.contains(".brainignore"),
            "the vault remedy must be executable and name the real config surface: {row:?}"
        );
    }

    #[test]
    fn vault_indexing_still_skips_build_and_dependency_directories_it_admits_dot_claude_from() {
        // nw-436 review, FIX 1 (the finding that blocked the first pass):
        // switching vault walks from `crate::index::SKIP_DIRS` (32 entries) to
        // `index_md.rs`'s OWN list (originally 9 entries) admitted `.claude`
        // (intended) AND 24 other directory names nobody decided to admit —
        // `.venv`, `vendor`, `coverage`, `playwright-report`, `Pods`, and more.
        // A vault living near a Python/Node project would have silently
        // ingested thousands of vendored README/CHANGELOG files into a
        // personal knowledge graph — a WORSE version of the defect nw-436
        // exists to fix. This pins the NEGATIVE case the two `.claude` tests
        // above do not: these names must still be pruned (and disclosed) in a
        // vault, even though `.claude` now is not.
        let (_dir, root) = make_vault(&[
            ("real.md", "# Real\n"),
            (".venv/lib/README.md", "# Should not count\n"),
            ("vendor/some_pkg/CHANGELOG.md", "# Should not count\n"),
            ("coverage/lcov-report/README.md", "# Should not count\n"),
            ("playwright-report/data/README.md", "# Should not count\n"),
        ]);

        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.notes_count, 1,
            "only real.md should be indexed — build/dependency dirs must stay pruned: {:?}",
            result.skipped
        );
        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "Real");

        for name in [".venv", "vendor", "coverage", "playwright-report"] {
            assert!(
                result.skipped.iter().any(|sf| sf.path == name),
                "{name} must be disclosed as pruned, not merely absent: {:?}",
                result.skipped
            );
        }
    }

    #[test]
    fn a_target_notes_folder_is_indexed_unless_it_is_cargo_build_output() {
        // nw-652, vault side. The vault walk and the `path_has_vault_skip_dir`
        // post-filter share one gated predicate; if the post-filter kept the
        // name-only rule it would SILENTLY drop what the walk admitted (the
        // walk records no prune for it, so nothing would be disclosed).
        //
        // `.brainignore` is a SEPARATE, operator-edited layer whose built-in
        // default also lists `**/target/**`; that stays (it is disclosed as a
        // `.brainignore` match and the operator can edit it). This vault ships
        // its own `.brainignore` without it, so what is measured here is the
        // skip-dir layer alone.
        let (_dir, root) = make_vault(&[
            (".brainignore", "**/.obsidian/**\n"),
            ("target/Range Day.md", "# Range Day\n"),
            ("tool/Cargo.toml", "[package]\nname = \"tool\"\n"),
            ("tool/target/doc/README.md", "# Should not count\n"),
        ]);

        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let titles: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|note| note.title)
            .collect();
        assert_eq!(
            titles,
            vec!["Range Day".to_string()],
            "{:?}",
            result.skipped
        );
        assert!(
            result.skipped.iter().any(|sf| sf.path == "tool/target"),
            "cargo output beside a manifest is still pruned and disclosed: {:?}",
            result.skipped
        );
    }

    #[test]
    fn the_default_brainignore_still_excludes_a_target_notes_folder_and_says_so() {
        // COUNTERWEIGHT to the test above: nw-652 changed the skip-dir layer,
        // not `.brainignore`. With no `.brainignore` the default pattern still
        // excludes `target/**` — visibly, as a `.brainignore` match.
        let (_dir, root) = make_vault(&[("target/Range Day.md", "# Range Day\n")]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.notes_count, 0);
        assert!(
            result
                .skipped
                .iter()
                .any(|sf| sf.path == "target/Range Day.md" && sf.reason.contains(".brainignore")),
            "{:?}",
            result.skipped
        );
    }

    #[test]
    fn note_size_policy_remains_one_mib_at_exact_boundaries() {
        let note = |title: &str, size: usize| {
            let prefix = format!("# {title}\n\n");
            format!("{prefix}{}", "x".repeat(size - prefix.len()))
        };
        let below = note("Below", MAX_NOTE_SIZE_BYTES as usize - 1);
        let at = note("At", MAX_NOTE_SIZE_BYTES as usize);
        let above = note("Above", MAX_NOTE_SIZE_BYTES as usize + 1);
        let (_dir, root) = make_vault(&[
            ("below.md", below.as_str()),
            ("at.md", at.as_str()),
            ("above.md", above.as_str()),
        ]);

        let (result, _) = index_markdown_directory_in_memory(&root, "default", "limits").unwrap();
        assert_eq!(result.notes_count, 2, "limit - 1 and limit are indexed");
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].path, "above.md");
        assert_eq!(result.skipped[0].reason_code, SkipReasonCode::Oversized);
        assert_eq!(
            result.skipped[0].observed_bytes,
            Some(MAX_NOTE_SIZE_BYTES + 1)
        );
        assert_eq!(result.skipped[0].limit_bytes, Some(MAX_NOTE_SIZE_BYTES));
    }

    #[test]
    fn filesystem_index_honors_configured_note_size_limit() {
        let limit = 4096u64;
        let note_limits = crate::index_limits::NoteLimits::new(limit).unwrap();
        let keep = "# Keep\n\nsmall\n";
        let too_big = format!("# Big\n\n{}", "x".repeat(limit as usize));
        let (_dir, root) = make_vault(&[("keep.md", keep), ("big.md", too_big.as_str())]);
        let db_path = root.join("scratch.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let result = index_markdown_directory_with_store_and_deletion_count_and_note_limits(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
            note_limits,
        )
        .unwrap();
        assert_eq!(result.index.notes_count, 1);
        assert_eq!(result.index.skipped.len(), 1);
        assert_eq!(result.index.skipped[0].path, "big.md");
        assert_eq!(result.index.skipped[0].limit_bytes, Some(limit));
        assert_eq!(
            result.index.skipped[0].reason_code,
            SkipReasonCode::Oversized
        );
    }

    /// QA regression (#513): a vault name the store refuses (a control
    /// character, usually from the folder name) used to be rejected inside
    /// the bulk write, after the durable `.index-dirty` marker was made. The
    /// dropped guard kept the marker, so every later vault write failed with
    /// "refusing to overwrite a dirty publication". The refusal must come
    /// first, on both refresh routes, and leave the next write working.
    #[test]
    fn unstorable_vault_name_is_refused_before_the_publication_marker() {
        let (dir, root) = make_vault(&[("ok.md", "# Ok\n\nbody\n")]);
        let db_path = dir.path().join("graph.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let marker = crate::sidecar_path(&db_path, ".index-dirty");
        let since = std::time::SystemTime::UNIX_EPOCH;

        let full = index_markdown_directory_with_store(
            &store,
            &root,
            &db_path,
            "default",
            "bad\u{7}name",
            &[],
        );
        let message = format!(
            "{:#}",
            full.err().expect("control character must be refused")
        );
        assert!(message.contains("--name"), "{message}");
        assert!(!marker.exists(), "a refused add must not leave {marker:?}");

        let incremental = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "default",
            "bad\u{1b}name",
            since,
            &[],
        );
        let message = format!("{:#}", incremental.err().expect("--since route too"));
        assert!(message.contains("--name"), "{message}");
        assert!(
            !marker.exists(),
            "a refused --since add must not leave {marker:?}"
        );

        // The next write is not wedged.
        let ok = index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[])
            .unwrap();
        assert_eq!(ok.notes_count, 1);
        assert!(!marker.exists());
    }

    #[test]
    fn refresh_persists_skipped_files_sidecar() {
        let note = |title: &str, size: usize| {
            let prefix = format!("# {title}\n\n");
            format!("{prefix}{}", "x".repeat(size - prefix.len()))
        };
        let above = note("Above", MAX_NOTE_SIZE_BYTES as usize + 1);
        let half_plus = note("Near", (MAX_NOTE_SIZE_BYTES as f64 * 0.55).ceil() as usize);
        let half_minus = note("Safe", (MAX_NOTE_SIZE_BYTES as f64 * 0.45).floor() as usize);
        let (_dir, root) = make_vault(&[
            ("keep.md", "# Keep\n"),
            ("near.md", half_plus.as_str()),
            ("safe.md", half_minus.as_str()),
            ("big.md", above.as_str()),
        ]);
        let db_path = root.join("scratch.lbug");
        let result = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(result.index.notes_count, 3);
        assert_eq!(result.index.skipped.len(), 1);
        assert_eq!(result.index.skipped[0].path, "big.md");
        assert_eq!(result.notes_near_size_limit.len(), 1);
        assert_eq!(result.notes_near_size_limit[0].path, "near.md");

        let sidecar = load_skipped_notes_sidecar(&db_path);
        assert_eq!(sidecar.version, 1);
        let skipped = sidecar.merged_skipped();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, "big.md");
        assert_eq!(skipped[0].reason_code, SkipReasonCode::Oversized);
        let near = sidecar.merged_near();
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].path, "near.md");
    }

    /// nw-736: skipped and near-size rows are keyed by vault root. A full
    /// refresh of vault B must keep vault A's near-size row, and status
    /// merges both vaults. Removing A drops only A's rows.
    #[test]
    fn full_refresh_keeps_the_other_vaults_near_size_disclosure() {
        let limit = 1024u64;
        let note_limits = crate::index_limits::NoteLimits::new(limit).unwrap();
        let note = |title: &str, size: usize| {
            let prefix = format!("# {title}\n\n");
            format!("{prefix}{}", "x".repeat(size - prefix.len()))
        };
        let near_a = note("Near A", 800);
        let near_b = note("Near B", 900);
        let (_dir_a, root_a) =
            make_vault(&[("near-a.md", near_a.as_str()), ("keep-a.md", "# A\n")]);
        let (_dir_b, root_b) =
            make_vault(&[("near-b.md", near_b.as_str()), ("keep-b.md", "# B\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        let refresh = |root: &std::path::Path, name: &str| {
            index_markdown_directory_with_ignore_and_deletion_count_and_note_limits(
                root,
                &db_path,
                "default",
                name,
                &[],
                note_limits,
            )
            .unwrap()
        };

        refresh(&root_a, "vault-a");
        let near_paths = |near: &serde_json::Value| -> Vec<String> {
            near["notes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|note| note["path"].as_str().unwrap().to_string())
                .collect()
        };
        let (_, near) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(near["count"], serde_json::json!(1), "{near}");
        assert_eq!(near_paths(&near), vec!["near-a.md".to_string()], "{near}");

        refresh(&root_b, "vault-b");
        let (_, near) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(near["count"], serde_json::json!(2), "{near}");
        let mut paths = near_paths(&near);
        paths.sort();
        assert_eq!(
            paths,
            vec!["near-a.md".to_string(), "near-b.md".to_string()],
            "{near}"
        );

        let sidecar = load_skipped_notes_sidecar(&db_path);
        let key_a = std::fs::canonicalize(&root_a)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let key_b = std::fs::canonicalize(&root_b)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            sidecar
                .notes_near_size_limit
                .get(&key_a)
                .map(|rows| rows.len()),
            Some(1),
            "vault A keeps its own key: {sidecar:?}"
        );
        assert_eq!(
            sidecar
                .notes_near_size_limit
                .get(&key_b)
                .map(|rows| rows.len()),
            Some(1),
            "vault B is keyed apart from A: {sidecar:?}"
        );

        forget_vault_skipped_notes(&db_path, std::path::Path::new(&key_a));
        let (_, near) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(near["count"], serde_json::json!(1), "{near}");
        assert_eq!(near_paths(&near), vec!["near-b.md".to_string()], "{near}");
        assert!(
            !load_skipped_notes_sidecar(&db_path)
                .notes_near_size_limit
                .contains_key(&key_a),
            "removing A clears only A's near-size row"
        );
    }

    /// nw-736: A's 51st near-size note is dropped on A's write. B's full
    /// refresh reloads only the 50 survivors and must keep A's stored bit.
    /// Status ORs the per-vault bits.
    #[test]
    fn full_refresh_keeps_the_other_vaults_near_size_truncation() {
        let limit = 1024u64;
        let note_limits = crate::index_limits::NoteLimits::new(limit).unwrap();
        let notes_a: Vec<(String, String)> = (0..51)
            .map(|index| {
                let body = "x".repeat(700);
                (
                    format!("near-a-{index:02}.md"),
                    format!("# Near {index:02}\n\n{body}"),
                )
            })
            .collect();
        let files_a: Vec<(&str, &str)> = notes_a
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let (_dir_a, root_a) = make_vault(&files_a);
        let near_b = format!("# Near B\n\n{}", "y".repeat(700));
        let (_dir_b, root_b) =
            make_vault(&[("near-b.md", near_b.as_str()), ("keep-b.md", "# B\n")]);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("brain.lbug");
        let refresh = |root: &std::path::Path, name: &str| {
            index_markdown_directory_with_ignore_and_deletion_count_and_note_limits(
                root,
                &db_path,
                "default",
                name,
                &[],
                note_limits,
            )
            .unwrap()
        };

        refresh(&root_a, "vault-a");
        let (_, near) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(near["count"], serde_json::json!(50), "{near}");
        assert_eq!(near["truncated"], serde_json::json!(true), "{near}");

        refresh(&root_b, "vault-b");
        let (_, near) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(near["count"], serde_json::json!(51), "{near}");
        assert_eq!(near["truncated"], serde_json::json!(true), "{near}");

        let sidecar = load_skipped_notes_sidecar(&db_path);
        let key_a = std::fs::canonicalize(&root_a)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let key_b = std::fs::canonicalize(&root_b)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            sidecar.near_limit_truncated.get(&key_a).copied(),
            Some(true),
            "vault A keeps the bit from its own pre-cap length: {sidecar:?}"
        );
        assert!(
            !sidecar.near_limit_truncated.contains_key(&key_b),
            "vault B's under-cap write does not take a bit: {sidecar:?}"
        );
    }

    #[test]
    fn brain_refresh_lists_notes_near_the_size_limit() {
        let note = |title: &str, size: usize| {
            let prefix = format!("# {title}\n\n");
            format!("{prefix}{}", "x".repeat(size - prefix.len()))
        };
        let near = note("Near", (MAX_NOTE_SIZE_BYTES as f64 * 0.55).ceil() as usize);
        let (_dir, root) = make_vault(&[("near.md", near.as_str())]);
        let db_path = root.join("scratch.lbug");
        let result = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();
        let summary = format_markdown_refresh_summary(&result);
        assert!(
            summary.contains("near.md") && summary.contains("approaching the size limit"),
            "{summary}"
        );
        assert!(
            !summary.contains("Coverage DEGRADED"),
            "near-limit notes must not degrade coverage: {summary}"
        );
    }

    #[test]
    fn refresh_summary_itemises_each_skipped_note_like_brain_add_does() {
        // nw-196. `brain add`'s vault arm already prints each skipped file's
        // path and reason (`"  {path} - {reason}"`, in `src/main.rs`);
        // `brain refresh`'s ONLY route to stdout is this shared summary
        // function (it is the sole call site in `src/main.rs`), and this
        // function used to print nothing past the aggregate count. Fixing it
        // HERE — rather than teaching `brain refresh` its own itemised
        // printer — is what makes `brain add` and `brain refresh` share one
        // reporting path instead of drifting into two, per the nw-217
        // lesson this whole batch is an instance of.
        let note = |title: &str, size: usize| {
            let prefix = format!("# {title}\n\n");
            format!("{prefix}{}", "x".repeat(size - prefix.len()))
        };
        let above = note("Above", MAX_NOTE_SIZE_BYTES as usize + 1);
        let (_dir, root) = make_vault(&[("keep.md", "# Keep\n"), ("big.md", above.as_str())]);
        let db_path = root.join("scratch.lbug");

        let result = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(result.index.skipped.len(), 1);

        let summary = format_markdown_refresh_summary(&result);
        assert!(
            summary.contains("Coverage DEGRADED: 1 note file(s) skipped."),
            "{summary}"
        );
        assert!(
            summary.contains("big.md") && summary.contains("exceeds"),
            "the path and reason `brain add` already prints must appear in the \
             SAME summary `brain refresh` prints, not stay refresh-only \
             information the user has no way to see: {summary}"
        );
    }

    #[test]
    fn explicit_exclusions_remain_visible_without_degrading_eligible_coverage() {
        let (_dir, root) = make_vault(&[("keep.md", "# Keep\n"), ("ignore.md", "# Ignore\n")]);
        let db = root.join("scratch.lbug");
        for from_file in [false, true] {
            let ignore = if from_file {
                std::fs::write(root.join(".brainignore"), "ignore.md\n").unwrap();
                vec![]
            } else {
                vec!["ignore.md".to_string()]
            };
            let mut result = index_markdown_directory_with_ignore_and_deletion_count(
                &root, &db, "default", "v", &ignore,
            )
            .unwrap();
            assert_eq!(result.index.notes_count, 1);
            let summary = format_markdown_refresh_summary(&result);
            assert!(!summary.contains("Coverage DEGRADED"), "{summary}");
            assert!(
                summary.contains("Excluded by request: 1") && summary.contains("ignore.md"),
                "{summary}"
            );
            result.index.skipped.push(SkippedFile::new(
                "large.md",
                SkipReasonCode::Oversized,
                "too large",
            ));
            let mixed = format_markdown_refresh_summary(&result);
            assert!(
                mixed.contains("Coverage DEGRADED: 1") && mixed.contains("Excluded by request: 1"),
                "{mixed}"
            );
        }
    }

    #[test]
    fn handles_nested_directories() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n"),
            ("sub/b.md", "# B\n"),
            ("sub/deep/c.md", "# C\n"),
        ]);

        let (result, _) = index_markdown_directory_in_memory(&root, "default", "x").unwrap();
        assert_eq!(result.notes_count, 3);
    }

    #[test]
    fn empty_vault_succeeds_with_zero_notes() {
        let (_dir, root) = make_vault(&[]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "empty").unwrap();
        assert_eq!(result.notes_count, 0);
    }

    #[test]
    fn formats_unix_epoch_correctly() {
        // 1_716_466_800 = 2024-05-23T12:20:00Z (verified via `date -u -r 1716466800`).
        let s = format_system_time(
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_716_466_800),
        );
        assert_eq!(s.as_deref(), Some("2024-05-23T12:20:00Z"));
    }

    // ── Pass-2 wikilink/tag tests ─────────────────────────────────────────

    /// nw-100: a path-qualified wikilink is Obsidian's RELATIVE-path syntax and
    /// must resolve.
    ///
    /// `by_path` is keyed on full vault-relative paths, so priority 1 only ever
    /// tried the bare target. `[[plans/Target]]` written in
    /// `Workspaces/ExampleProject/_Overview.md` means
    /// `Workspaces/ExampleProject/plans/Target.md`, which never matched — so
    /// every path-qualified link in the vault resolved to nothing (45 of them,
    /// all reported at confidence 0.0).
    #[test]
    fn resolves_a_path_relative_to_the_source_folder() {
        let (_dir, root) = make_vault(&[
            (
                "Workspaces/ExampleProject/_Overview.md",
                "# Overview\n\nSee [[plans/Rollout Plan]].\n",
            ),
            (
                "Workspaces/ExampleProject/plans/Rollout Plan.md",
                "# Rollout Plan\n\nbody\n",
            ),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(
            result.resolved_link_edges, 1,
            "a source-folder-relative path must resolve"
        );
        assert_eq!(result.unresolved_link_occurrences, 0);
    }

    /// A full vault-relative path must keep working — that was the only form
    /// priority 1 ever handled.
    #[test]
    fn resolves_a_full_vault_relative_path() {
        let (_dir, root) = make_vault(&[
            (
                "notes/index.md",
                "# Index\n\nSee [[Workspaces/ExampleProject/plans/Target]].\n",
            ),
            (
                "Workspaces/ExampleProject/plans/Target.md",
                "# Target\n\nbody\n",
            ),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
        assert_eq!(result.unresolved_link_occurrences, 0);
    }

    /// A path-qualified link that matches nothing must still be unresolved —
    /// the folder-relative attempt must not start inventing matches.
    #[test]
    fn a_path_qualified_link_to_nowhere_stays_unresolved() {
        let (_dir, root) = make_vault(&[(
            "Workspaces/ExampleProject/_Overview.md",
            "# Overview\n\nSee [[plans/Does Not Exist]].\n",
        )]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 0);
        assert_eq!(result.unresolved_link_occurrences, 1);
    }

    #[test]
    fn resolves_unique_title_wikilink() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\nSee [[B]].\n"),
            ("b.md", "# B\n\nI am B.\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
        assert_eq!(result.unresolved_link_occurrences, 0);
    }

    #[test]
    fn unresolved_wikilink_counted() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n\n[[Nonexistent Target]]\n")]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 0);
        assert_eq!(result.unresolved_link_occurrences, 1);
    }

    #[test]
    fn alias_match_resolves_wikilink() {
        let (_dir, root) = make_vault(&[
            (
                "auth.md",
                "---\naliases: [\"AuthSvc\", \"Auth Service\"]\n---\n# Authentication\n",
            ),
            ("caller.md", "# Caller\n\nWe use [[AuthSvc]].\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
    }

    #[test]
    fn path_match_resolves_wikilink() {
        let (_dir, root) = make_vault(&[
            ("subdir/target.md", "# T\n\nbody\n"),
            ("root.md", "# R\n\nLink [[subdir/target]].\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
    }

    #[test]
    fn global_stem_match_resolves_cross_folder_wikilink() {
        // Obsidian shortest-path: [[Boost Billing]] from another folder must
        // resolve to projects/Boost Billing.md by filename stem, even though
        // the note's title differs and it declares no alias. This was the
        // ~25%-resolution-rate bug: only title/alias/same-folder matched.
        let (_dir, root) = make_vault(&[
            ("projects/Boost Billing.md", "# Billing PRD\n\nbody\n"),
            ("logs/daily.md", "# Daily\n\nShipped [[Boost Billing]].\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
        assert_eq!(result.unresolved_link_occurrences, 0);
    }

    #[test]
    fn same_folder_match_outranks_global_stem() {
        // Two notes share the stem `target`; the source sits next to one of
        // them. Same-folder (priority 3) must win over the global-stem tier
        // and pick the sibling, not leave the link ambiguous.
        let (_dir, root) = make_vault(&[
            ("f/x.md", "# X\n\nSee [[target]].\n"),
            ("f/target.md", "# Alpha\n\nbody\n"),
            ("g/target.md", "# Beta\n\nbody\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);

        let notes = store.list_notes(None).unwrap();
        let uid_of = |path_frag: &str| {
            notes
                .iter()
                .find(|n| n.file_path.contains(path_frag))
                .map(|n| n.uid.clone())
                .unwrap()
        };
        let edges = store.note_wikilink_edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].0, uid_of("f/x.md"));
        assert_eq!(
            edges[0].1,
            uid_of("f/target.md"),
            "same-folder sibling must beat the cross-folder stem match"
        );
    }

    #[test]
    fn ambiguous_global_stem_stays_unresolved() {
        // Two notes share the stem and the source is in a third folder: no
        // tier can break the tie, so the link must count as unresolved rather
        // than guess.
        let (_dir, root) = make_vault(&[
            ("logs/daily.md", "# Daily\n\nSee [[target]].\n"),
            ("f/target.md", "# Alpha\n\nbody\n"),
            ("g/target.md", "# Beta\n\nbody\n"),
        ]);
        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 0);
        assert_eq!(result.unresolved_link_occurrences, 1);
    }

    #[test]
    fn release_missing_anchor_stays_unresolved() {
        let (_dir, root) = make_vault(&[
            ("target.md", "# Target\n\n## Setup\nbody\n"),
            (
                "caller.md",
                "# Caller\n\n[[Target#Setup]] [[Target#Missing]] [[Target#Other]] [[Absent#Setup]]\n",
            ),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
        assert_eq!(result.unresolved_link_occurrences, 3);
        assert_eq!(result.unresolved_link_section_targets, 3);
        assert_eq!(result.unresolved_link_targets, 3);
        let targets: HashSet<_> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|record| record.4)
            .collect();
        assert_eq!(
            targets,
            HashSet::from([
                "Target#Missing".into(),
                "Target#Other".into(),
                "Absent#Setup".into()
            ])
        );
        assert_eq!(wikilink_note_target("Target#Missing"), "Target");
    }

    #[test]
    fn release_missing_anchor_lifecycle_relinks_unchanged_source() {
        let (_dir, root) = make_vault(&[
            ("target.md", "# Target\n\n## Setup\nbody\n"),
            ("caller.md", "# Caller\n\n## Depends On\n[[Target#Setup]]\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db, "owned", "v", &[]).unwrap();
        // Keep the caller older than each cutoff without sleeps, proving that
        // incoming-edge/unresolved-record closure (not reparsing every file)
        // discovers it after target-only edits.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(root.join("caller.md"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        let since = std::time::UNIX_EPOCH + std::time::Duration::from_secs(2);
        for (body, broken) in [
            ("# Target\nbody\n", true),
            ("# Target\n\n## Setup\nrestored\n", false),
            ("# Target\n\n## Renamed\nrenamed\n", true),
            ("# Target\n\n## Setup\nrestored again\n", false),
        ] {
            fs::write(root.join("target.md"), body).unwrap();
            let before = store.graph_generation();
            let result = index_markdown_directory_since_with_store_and_ignore(
                &store,
                &root,
                "owned",
                "v",
                since,
                &[],
            )
            .unwrap();
            assert_eq!(
                result.notes_updated, 1,
                "only the target is a changed source"
            );
            assert_eq!(store.graph_generation(), before + 1);
            assert_eq!(
                result.publication.disposition,
                crate::manifest::GraphMutationPublicationDisposition::CommittedComplete
            );
            let unresolved = store.all_unresolved_wikilinks().unwrap();
            assert_eq!(unresolved.len(), usize::from(broken));
            if broken {
                assert_eq!(unresolved[0].4, "Target#Setup");
            }
            assert_eq!(store.count_wikilink_edges().unwrap(), usize::from(!broken));
            assert_eq!(
                store.typed_note_edges().unwrap().len(),
                usize::from(!broken)
            );
        }
    }

    #[test]
    fn release_relative_anchor_restoration_relinks_unchanged_callers() {
        let references = [
            ("sub/up.md", "../target#Setup"),
            ("sub/up_ext.md", "../target.md#Setup"),
            ("dot.md", "./target#Setup"),
            ("dot_ext.md", "./target.md#Setup"),
            ("sub/prefixed.md", "work:../target#Setup"),
        ];
        let (_dir, root) = make_vault(&[("target.md", "# Target\nmissing heading\n")]);
        fs::create_dir_all(root.join("sub")).unwrap();
        for (path, target) in references {
            fs::write(root.join(path), format!("# Caller\n\n[[{target}]]\n")).unwrap();
        }
        let store = GraphStore::in_memory().unwrap();
        let db = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db, "owned", "v", &[]).unwrap();
        let expected: HashSet<String> = references
            .iter()
            .map(|(_, target)| target.to_string())
            .collect();
        let initial: HashSet<String> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|row| row.4)
            .collect();
        assert_eq!(
            initial, expected,
            "raw fragments and prefixes must survive diagnostics"
        );
        for (path, _) in references {
            std::fs::File::options()
                .write(true)
                .open(root.join(path))
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new()
                        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
                )
                .unwrap();
        }
        let since = std::time::UNIX_EPOCH + std::time::Duration::from_secs(2);
        for (body, broken) in [
            ("# Target\n\n## Setup\nrestored\n", false),
            ("# Target\nheading deleted\n", true),
            ("# Target\n\n## Setup\nrestored again\n", false),
        ] {
            fs::write(root.join("target.md"), body).unwrap();
            let before = store.graph_generation();
            let result = index_markdown_directory_since_with_store_and_ignore(
                &store,
                &root,
                "owned",
                "v",
                since,
                &[],
            )
            .unwrap();
            assert_eq!(
                result.notes_updated, 1,
                "unchanged callers must be discovered through relinking"
            );
            assert_eq!(store.graph_generation(), before + 1);
            assert_eq!(
                result.publication.disposition,
                crate::manifest::GraphMutationPublicationDisposition::CommittedComplete
            );
            let unresolved: HashSet<String> = store
                .all_unresolved_wikilinks()
                .unwrap()
                .into_iter()
                .map(|row| row.4)
                .collect();
            if broken {
                assert_eq!(unresolved, expected);
            } else {
                assert!(unresolved.is_empty());
            }
            assert_eq!(
                store.count_wikilink_edges().unwrap(),
                if broken { 0 } else { references.len() }
            );
        }
    }

    #[test]
    fn heading_anchor_resolves_to_heading_node() {
        let (_dir, root) = make_vault(&[
            (
                "target.md",
                "# T\n\n## Setup\n\nsetup body\n\n## Usage\n\nusage body\n",
            ),
            ("caller.md", "# C\n\nSee [[T#Setup]].\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);

        // Verify the wikilink went to the Heading variant.
        let count = store.count_wikilink_edges().unwrap();
        assert_eq!(count, 1);
    }

    /// nw-957: heading-path anchors follow the heading hierarchy, a
    /// punctuation-only or empty heading is never a link target, and a
    /// generated duplicate slug does not capture a real "Notes 1" heading.
    #[test]
    fn heading_path_anchors_empty_slugs_and_duplicate_slugs() {
        let (_dir, root) = make_vault(&[
            (
                "Anchors.md",
                "# Anchors\n\n## A\n\n### B\n\n## !!!\n\n# Notes\n\n# Notes\n\n# Notes 1\n",
            ),
            (
                "Links.md",
                "# Links\n\n[[Anchors#A#B]]\n\n[[Anchors#B#A]]\n\n[[Anchors#!!!]]\n\n[[Anchors#]]\n\n[[Anchors#Notes 1]]\n\n[[Anchors#Anchors#A#B]]\n",
            ),
        ]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let notes = store.list_notes(None).unwrap();
        let anchors_uid = notes
            .iter()
            .find(|note| note.file_path == "Anchors.md")
            .unwrap()
            .uid
            .clone();
        let headings = store.list_headings_by_vault(&vault.uid).unwrap();
        let heading_text = |uid: &str| {
            headings
                .iter()
                .find(|heading| heading.uid == uid)
                .map(|heading| heading.text.clone())
        };

        let heading_edges: HashMap<String, String> = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_HEADING", "dst:Heading")
            .unwrap()
            .into_iter()
            .map(|edge| (edge.4, edge.1))
            .collect();
        assert_eq!(heading_edges.len(), 3, "{heading_edges:?}");
        assert_eq!(
            heading_text(&heading_edges["Anchors#A#B"]).as_deref(),
            Some("B")
        );
        assert_eq!(
            heading_text(&heading_edges["Anchors#Anchors#A#B"]).as_deref(),
            Some("B")
        );
        assert_eq!(
            heading_text(&heading_edges["Anchors#Notes 1"]).as_deref(),
            Some("Notes 1")
        );

        let note_edges: Vec<_> = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_NOTE", "dst:Note")
            .unwrap();
        assert_eq!(note_edges.len(), 1, "{note_edges:?}");
        assert_eq!(note_edges[0].4, "Anchors#");
        assert_eq!(note_edges[0].1, anchors_uid);

        let unresolved: HashSet<_> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|record| record.4)
            .collect();
        assert_eq!(
            unresolved,
            HashSet::from(["Anchors#B#A".into(), "Anchors#!!!".into()])
        );
        let broken = crate::brain_docgraph::broken_links(&store, 3).unwrap();
        let broken_text: HashSet<_> = broken
            .iter()
            .map(|link| link.wikilink_text.as_str())
            .collect();
        assert_eq!(broken_text, HashSet::from(["Anchors#B#A", "Anchors#!!!"]));
    }

    /// nw-957: a path anchor matches only a heading nested under the named
    /// ancestors, not the same slug under a different parent.
    #[test]
    fn heading_path_requires_the_ancestor_chain() {
        let (_dir, root) = make_vault(&[
            ("T.md", "# T\n\n## P1\n\n### Setup\n\n## P2\n\n### Other\n"),
            (
                "Links.md",
                "# Links\n\n[[T#P1#Setup]]\n\n[[T#P2#Setup]]\n\n[[T#T#P1#Setup]]\n",
            ),
        ]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let unresolved: HashSet<_> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|record| record.4)
            .collect();
        assert_eq!(unresolved, HashSet::from(["T#P2#Setup".into()]));
    }

    /// Index `files`; return each resolved heading link as
    /// `link text -> (heading text, start line)` and the unresolved link texts.
    fn heading_link_outcomes(
        files: &[(&str, &str)],
    ) -> (HashMap<String, (String, u32)>, HashSet<String>) {
        let (_dir, root) = make_vault(files);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let headings = store.list_headings_by_vault(&vault.uid).unwrap();
        let resolved = store
            .wikilink_edges_for_vault(&vault.uid, "WIKILINK_TO_HEADING", "dst:Heading")
            .unwrap()
            .into_iter()
            .filter_map(|edge| {
                let heading = headings.iter().find(|heading| heading.uid == edge.1)?;
                Some((edge.4, (heading.text.clone(), heading.start_line)))
            })
            .collect();
        let unresolved = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|record| record.4)
            .collect();
        (resolved, unresolved)
    }

    /// A note with thousands of same-named child headings resolves path links
    /// to the child under the named parent, and a path whose parent does not
    /// exist is unresolved, without walking every earlier heading per
    /// candidate (the ancestor chain is precomputed once per note).
    #[test]
    fn heading_path_resolution_scales_with_many_same_named_headings() {
        const DAYS: usize = 3000;
        let mut journal = String::new();
        for day in 0..DAYS {
            journal.push_str(&format!("## Day {day}\n\n### Entry\n\n"));
        }
        let mut caller = String::from("# L\n\n");
        let probes = [0usize, 1, 1499, DAYS - 1];
        for day in probes {
            caller.push_str(&format!("[[Journal#Day {day}#Entry]]\n\n"));
        }
        for missing in 0..150 {
            caller.push_str(&format!("[[Journal#Missing {missing}#Entry]]\n\n"));
        }
        let (resolved, unresolved) =
            heading_link_outcomes(&[("Journal.md", journal.as_str()), ("L.md", caller.as_str())]);
        for day in probes {
            assert_eq!(
                resolved[&format!("Journal#Day {day}#Entry")],
                ("Entry".to_string(), (4 * day + 3) as u32),
                "day {day}"
            );
        }
        assert_eq!(unresolved.len(), 150);
        assert!(unresolved.contains("Journal#Missing 0#Entry"));
    }

    /// nw-957: a path may skip a level (`# A` then `### B`).
    #[test]
    fn heading_path_allows_a_skipped_level() {
        let (resolved, unresolved) =
            heading_link_outcomes(&[("T.md", "# A\n\n### B\n"), ("L.md", "# L\n\n[[T#A#B]]\n")]);
        assert!(unresolved.is_empty(), "{unresolved:?}");
        assert_eq!(resolved["T#A#B"].0, "B");
    }

    /// nw-957: a punctuation-only heading in between is the real ancestor, so
    /// it cannot be skipped to reach the heading above it.
    #[test]
    fn ineligible_heading_stays_in_the_ancestor_chain() {
        let (resolved, unresolved) = heading_link_outcomes(&[
            ("T.md", "## P\n\n# !!!\n\n### Q\n"),
            ("L.md", "# L\n\n[[T#P#Q]]\n\n[[T#Q]]\n"),
        ]);
        assert_eq!(unresolved, HashSet::from(["T#P#Q".to_string()]));
        assert_eq!(resolved["T#Q"].0, "Q");
    }

    /// nw-957 review: headings whose own text contains `#` still resolve by
    /// their full text; a path never binds to a fused heading such as `AB`.
    #[test]
    fn headings_containing_a_hash_resolve_by_full_text() {
        let (resolved, unresolved) = heading_link_outcomes(&[
            (
                "T.md",
                "# T\n\n## C# basics\n\n## Issue #12\n\n## F#\n\n## #todo\n\n## AB\n\n## A\n",
            ),
            (
                "L.md",
                "# L\n\n[[T#C# basics]]\n\n[[T#Issue #12]]\n\n[[T#F#]]\n\n[[T##todo]]\n\n[[T#A#B]]\n\n[[T#A#]]\n",
            ),
        ]);
        assert_eq!(resolved["T#C# basics"].0, "C# basics");
        assert_eq!(resolved["T#Issue #12"].0, "Issue #12");
        assert_eq!(resolved["T#F#"].0, "F#");
        assert_eq!(resolved["T##todo"].0, "#todo");
        assert_eq!(
            unresolved,
            HashSet::from(["T#A#B".to_string(), "T#A#".to_string()])
        );
    }

    /// nw-957 review: `[[T#Issue #12]]` is the path `Issue` > `12` when those
    /// headings exist, even though a heading with the literal text
    /// `Issue #12` exists too: the path wins.
    #[test]
    fn heading_path_wins_over_a_literal_hash_heading() {
        let (resolved, unresolved) = heading_link_outcomes(&[
            ("T.md", "# T\n\n## Issue\n\n### 12\n\n## Issue #12\n"),
            ("L.md", "# L\n\n[[T#Issue #12]]\n"),
        ]);
        assert!(unresolved.is_empty(), "{unresolved:?}");
        assert_eq!(resolved["T#Issue #12"], ("12".to_string(), 5));
    }

    /// nw-957 review: a generated duplicate slug is a stored slug, so
    /// `[[T#notes-1]]` links the second `Notes` heading.
    #[test]
    fn a_generated_stored_slug_is_linkable() {
        let (resolved, unresolved) = heading_link_outcomes(&[
            ("T.md", "# T\n\n## Notes\n\n## Notes\n"),
            ("L.md", "# L\n\n[[T#notes-1]]\n"),
        ]);
        assert!(unresolved.is_empty(), "{unresolved:?}");
        assert_eq!(resolved["T#notes-1"], ("Notes".to_string(), 5));
    }

    /// nw-957: when a path and a whole-anchor match both exist, the path wins.
    #[test]
    fn heading_path_beats_the_whole_anchor_match() {
        let (resolved, unresolved) = heading_link_outcomes(&[
            ("T.md", "## C\n\n### basics\n\n## C# basics\n"),
            ("L.md", "# L\n\n[[T#C# basics]]\n"),
        ]);
        assert!(unresolved.is_empty(), "{unresolved:?}");
        assert_eq!(resolved["T#C# basics"].0, "basics");
    }

    /// nw-957: a block reference inside a heading path is unresolved.
    #[test]
    fn block_segment_inside_a_heading_path_is_unresolved() {
        let (_, unresolved) = heading_link_outcomes(&[
            ("T.md", "## A\n\n### blk\n"),
            ("L.md", "# L\n\n[[T#A#^blk]]\n"),
        ]);
        assert_eq!(unresolved, HashSet::from(["T#A#^blk".to_string()]));
    }

    /// nw-957: a repeated child name under different parents resolves to the
    /// child under the named parent (the second one has the slug `setup-1`).
    #[test]
    fn heading_path_picks_the_duplicate_under_the_named_parent() {
        let (resolved, unresolved) = heading_link_outcomes(&[
            ("T.md", "## P1\n\n### Setup\n\n## P2\n\n### Setup\n"),
            ("L.md", "# L\n\n[[T#P2#Setup]]\n\n[[T#P1#Setup]]\n"),
        ]);
        assert!(unresolved.is_empty(), "{unresolved:?}");
        assert_eq!(resolved["T#P1#Setup"], ("Setup".to_string(), 3));
        assert_eq!(resolved["T#P2#Setup"], ("Setup".to_string(), 7));
    }

    /// nw-957: a same-note anchor still resolves.
    #[test]
    fn same_note_heading_anchor_still_resolves() {
        let (_, unresolved) = heading_link_outcomes(&[("T.md", "# A\n\n[[#A]]\n")]);
        assert!(unresolved.is_empty(), "{unresolved:?}");
    }

    /// nw-957 review: the web resolver gets stored headings in no particular
    /// order; it must sort them before walking ancestors, and report a heading
    /// uid only for a heading target.
    #[test]
    fn web_resolver_orders_headings_and_reports_heading_uid_only_for_headings() {
        let (_dir, root) = make_vault(&[("T.md", "# T\n\n## A\n\n### B\n\n## C\n\n### B\n")]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let notes = store.list_notes(None).unwrap();
        let source = &notes[0];
        let mut headings = store.list_headings_by_vault(&vault.uid).unwrap();
        headings.sort_by_key(|heading| heading.start_line);
        let b_uids: Vec<String> = headings
            .iter()
            .filter(|heading| heading.text == "B")
            .map(|heading| heading.uid.clone())
            .collect();
        assert_eq!(b_uids.len(), 2);
        headings.reverse();

        let resolve =
            |target: &str| resolve_note_wikilink(source, &notes, &headings, target, &root);
        assert_eq!(
            resolve("T#C#B").unwrap().heading_uid.as_deref(),
            Some(b_uids[1].as_str())
        );
        assert_eq!(
            resolve("T#A#B").unwrap().heading_uid.as_deref(),
            Some(b_uids[0].as_str())
        );
        let bare = resolve("T#").unwrap();
        assert_eq!(bare.heading_uid, None);
        assert_eq!(bare.note_uid, source.uid);
        if let Ok(destination) = resolve("T#^nope") {
            assert_eq!(destination.heading_uid, None)
        }
    }

    /// nw-957 review: stored headings are sorted into document order.
    #[test]
    fn stored_note_context_orders_headings_by_line() {
        let (_dir, root) = make_vault(&[("T.md", "# T\n\n## A\n\n### B\n\n## C\n")]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let vault = store.list_vaults(None).unwrap().remove(0);
        let note = store.list_notes(None).unwrap().remove(0);
        let mut headings = store.list_headings_by_vault(&vault.uid).unwrap();
        headings.sort_by_key(|heading| std::cmp::Reverse(heading.start_line));
        let context = note_context_from_stored(&note, headings);
        assert_eq!(context.heading_slugs, ["t", "a", "b", "c"]);
        assert_eq!(context.heading_levels, [1, 2, 3, 2]);
        assert_eq!(context.heading_texts, ["T", "A", "B", "C"]);
    }

    /// QA vault: `[[Beta#^blk1]]` names an Obsidian block id, not a heading.
    /// It used to be slugified as a heading and recorded as unresolved.
    #[test]
    fn block_ref_anchor_resolves_against_block_ids() {
        let (_dir, root) = make_vault(&[
            ("beta.md", "# Beta\n\n## Section One\nSome text ^blk1\n"),
            (
                "alpha.md",
                "# Alpha\n\n[[Beta#^blk1]] [[Beta#^BLK1]] [[Beta#^nope]] [[Absent#^blk1]]\n",
            ),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 2);
        let targets: HashSet<_> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|record| record.4)
            .collect();
        assert_eq!(
            targets,
            HashSet::from(["Beta#^nope".into(), "Absent#^blk1".into()])
        );
        let broken = crate::brain_docgraph::broken_links(&store, 3).unwrap();
        let missing: HashMap<_, _> = broken
            .iter()
            .map(|link| (link.wikilink_text.as_str(), link.missing_anchor.as_deref()))
            .collect();
        assert_eq!(missing.get("Beta#^nope"), Some(&Some("^nope")));
        assert_eq!(missing.get("Absent#^blk1"), Some(&None));
    }

    /// nw-976: a block id that appears only inside a code fence is not a
    /// block reference, so a link to it stays unresolved.
    #[test]
    fn fenced_block_id_does_not_resolve_block_link() {
        let (_dir, root) = make_vault(&[
            (
                "beta.md",
                "# Beta\n\n```\ncode ^infence\n```\n\nReal text ^blk1\n",
            ),
            ("alpha.md", "# Alpha\n\n[[Beta#^infence]] [[Beta#^blk1]]\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.resolved_link_edges, 1);
        let targets: HashSet<_> = store
            .all_unresolved_wikilinks()
            .unwrap()
            .into_iter()
            .map(|record| record.4)
            .collect();
        assert_eq!(targets, HashSet::from(["Beta#^infence".into()]));
        let broken = crate::brain_docgraph::broken_links(&store, 3).unwrap();
        let missing: HashMap<_, _> = broken
            .iter()
            .map(|link| (link.wikilink_text.as_str(), link.missing_anchor.as_deref()))
            .collect();
        assert_eq!(missing.get("Beta#^infence"), Some(&Some("^infence")));
    }

    /// SECURITY regression test: a symlink whose target is outside the
    /// vault root must NOT be indexed. Verifies the architecture doc's
    /// path-traversal hardening on the indexer side.
    #[cfg(unix)]
    #[test]
    fn symlink_escaping_vault_is_skipped() {
        use std::os::unix::fs::symlink;
        // Two real notes in the vault plus a symlink pointing OUTSIDE.
        let (dir, root) = make_vault(&[("real.md", "# Real Note\n"), ("other.md", "# Another\n")]);
        // Create a file outside the vault and symlink to it from inside.
        let outside = dir.path().join("outside-secret.md");
        std::fs::write(&outside, "# SECRET\nshould not be indexed\n").unwrap();
        symlink(&outside, root.join("escape.md")).unwrap();

        let (_result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        // Only the two real notes should land. WalkDir with
        // `follow_links(false)` returns symlinks with file_type()
        // is_symlink()==true, not is_file()==true, so they're silently
        // dropped before reaching the file-handling path. The body of
        // `outside-secret.md` therefore never enters the graph — which
        // is the property that matters for the security guarantee.
        let titles: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|n| n.title)
            .collect();
        assert_eq!(titles.len(), 2, "got titles {titles:?}");
        assert!(titles.contains(&"Real Note".to_string()));
        assert!(titles.contains(&"Another".to_string()));
        assert!(
            !titles.iter().any(|t| t == "SECRET"),
            "outside-vault symlink content must not be indexed"
        );
    }

    /// Symlinks are not followed (see `symlink_escaping_vault_is_skipped`),
    /// and they are no longer silent either: a symlinked note or directory is
    /// listed as skipped with a `symlink` reason, on the full and `--since`
    /// routes alike. It is a policy skip (`unsupported`), so it neither
    /// degrades coverage nor blocks the vault's link derivation. A symlink
    /// that could hold no note (a non-Markdown file or unresolved non-Markdown link) and one
    /// `.brainignore` excludes are not listed.
    #[cfg(unix)]
    #[test]
    fn symlinked_notes_and_directories_are_disclosed_as_skipped() {
        use std::os::unix::fs::symlink;
        let (dir, root) = make_vault(&[
            ("real.md", "# Real\n"),
            ("sub/inner.md", "# Inner\n"),
            ("image.png", "png"),
        ]);
        let outside = dir.path().join("outside.md");
        std::fs::write(&outside, "# Outside\n").unwrap();
        symlink(&outside, root.join("escape.md")).unwrap();
        symlink(root.join("real.md"), root.join("alias.md")).unwrap();
        symlink(root.join("sub"), root.join("linked-dir")).unwrap();
        symlink(root.join("image.png"), root.join("image-link.png")).unwrap();
        symlink(root.join("missing.md"), root.join("dangling.md")).unwrap();
        symlink(root.join("missing.txt"), root.join("dangling.txt")).unwrap();
        symlink(root.join("loop2.md"), root.join("loop1.md")).unwrap();
        symlink(root.join("loop1.md"), root.join("loop2.md")).unwrap();
        symlink(root.join("real.md"), root.join("ignored-link.md")).unwrap();
        std::fs::write(root.join(".brainignore"), "ignored-link.md\n").unwrap();

        let expect = |skipped: &[SkippedFile], route: &str| {
            assert!(
                !vault_coverage_degraded(skipped),
                "{route}: symlink and .brainignore rows are not a coverage loss: {skipped:?}"
            );
            let mut symlinks: Vec<&str> = skipped
                .iter()
                .filter(|row| row.reason.contains("symlink"))
                .map(|row| row.path.as_str())
                .collect();
            symlinks.sort();
            assert_eq!(
                symlinks,
                vec![
                    "alias.md",
                    "dangling.md",
                    "escape.md",
                    "linked-dir",
                    "loop1.md",
                    "loop2.md"
                ],
                "{route}: {skipped:?}"
            );
            for row in skipped.iter().filter(|row| row.reason.contains("symlink")) {
                assert_eq!(row.reason_code, SkipReasonCode::Unsupported, "{route}");
                assert!(
                    !crate::markdown_derivation::is_coverage_gap(row),
                    "{route}: a symlink is policy, not a coverage gap"
                );
            }
        };

        let db_path = dir.path().join("brain.lbug");
        let full = index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        assert_eq!(full.notes_count, 2, "{:?}", full.skipped);
        expect(&full.skipped, "full refresh");

        std::fs::write(root.join("real.md"), "# Real\n\nedited\n").unwrap();
        let since =
            index_markdown_directory_since(&root, &db_path, "default", "v", std::time::UNIX_EPOCH)
                .unwrap();
        expect(&since.skipped, "--since refresh");
        let sidecar = load_skipped_notes_sidecar(&db_path);
        assert!(
            sidecar
                .merged_skipped()
                .iter()
                .any(|row| row.path == "linked-dir"),
            "the sidecar carries the disclosure: {sidecar:?}"
        );
    }

    #[test]
    fn unchanged_unwatchable_disclosure_does_not_replace_the_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(root.join("locked")).unwrap();
        let db = dir.path().join("brain.lbug");
        let ignore = globset::GlobSetBuilder::new().build().unwrap();
        let dirs = vec![(root.join("locked"), "Permission denied".to_string())];
        let replaces = || sidecar_persist_probe::count(&db);

        disclose_unwatchable_vault_dirs(Some(&db), &root, &ignore, &dirs);
        assert_eq!(replaces(), 1, "the first disclosure writes the row");
        let path = crate::sidecar_path(&db, SKIPPED_NOTES_SIDECAR_SUFFIX);
        let written = fs::read(&path).unwrap();

        disclose_unwatchable_vault_dirs(Some(&db), &root, &ignore, &dirs);
        assert_eq!(replaces(), 1, "the same set leaves the file alone");
        assert_eq!(fs::read(&path).unwrap(), written);

        let changed = vec![(root.join("locked"), "Input/output error".to_string())];
        disclose_unwatchable_vault_dirs(Some(&db), &root, &ignore, &changed);
        assert_eq!(replaces(), 2, "a changed detail replaces the file");
        let rows = load_skipped_notes_sidecar(&db).merged_skipped();
        assert!(
            rows.iter()
                .any(|row| row.path == "locked" && row.reason.contains("Input/output error")),
            "{rows:?}"
        );
    }

    #[test]
    fn watch_limit_disclosure_bypasses_ignore_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(root.join("node_modules")).unwrap();
        let db = dir.path().join("brain.lbug");
        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("node_modules/**").unwrap());
        let ignore = builder.build().unwrap();
        let dirs = vec![(
            root.join("node_modules/new"),
            crate::watch_tree::WATCH_LIMIT_DETAIL.to_string(),
        )];
        disclose_unwatchable_vault_dirs(Some(&db), &root, &ignore, &dirs);
        let rows = load_skipped_notes_sidecar(&db).merged_skipped();
        assert!(
            rows.iter()
                .any(|row| row.reason_code == SkipReasonCode::ReadError
                    && row.reason.contains("fs.inotify.max_user_watches"))
        );
        disclose_unwatchable_vault_dirs(Some(&db), &root, &ignore, &[]);
        assert!(
            !load_skipped_notes_sidecar(&db)
                .merged_skipped()
                .iter()
                .any(|row| row.reason.contains("fs.inotify.max_user_watches"))
        );
    }

    #[test]
    fn invalid_utf8_is_disclosed_then_cleared_after_incremental_repair() {
        let (_dir, root) =
            make_vault(&[("bad.md", "# Bad\n"), ("valid.md", "# Valid\n\n\u{fffd}\n")]);
        std::fs::write(root.join("bad.md"), b"# Bad\n\ninvalid \xff\n").unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        let full = index_markdown_directory_with_store_and_write_gate_cancellable(
            &GraphStore::open_or_create(&db).unwrap(),
            &root,
            &db,
            "default",
            "v",
            &[],
            crate::index_limits::NoteLimits::default(),
            None,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(full.index.notes_count, 2);
        assert_eq!(full.invalid_utf8_notes, vec!["bad.md"]);
        assert!(full.utf8_quality_complete);
        assert!(!vault_coverage_degraded(&full.index.skipped));
        let root = root.canonicalize().unwrap();
        let record = crate::lossy_notes::load(&db).unwrap();
        let check_store = GraphStore::open_or_create(&db).unwrap();
        assert!(record.matches_store(&check_store));
        let mut foreign = record.clone();
        foreign.publication_uuid = "different-publication".to_string();
        assert!(!foreign.matches_store(&check_store));
        drop(check_store);
        let paths = record.vaults.get(root.to_str().unwrap()).unwrap();
        assert!(paths.contains_key("bad.md"));
        assert!(
            !paths.contains_key("valid.md"),
            "a valid replacement character is not a decode error"
        );
        let status = skipped_notes_status_json(Some(&db)).0;
        assert_eq!(status["invalid_utf8"], 1);
        std::fs::write(root.join("bad.md"), "# Bad\n\nfixed\n").unwrap();
        let repaired =
            index_markdown_directory_since(&root, &db, "default", "v", std::time::UNIX_EPOCH)
                .unwrap();
        assert!(repaired.invalid_utf8_notes.is_empty());
        assert!(repaired.utf8_quality_complete);
        assert!(
            crate::lossy_notes::load(&db)
                .unwrap()
                .vaults
                .get(root.to_str().unwrap())
                .unwrap()
                .is_empty()
        );
        assert_eq!(skipped_notes_status_json(Some(&db)).0["invalid_utf8"], 0);
    }

    #[test]
    fn policy_only_skips_report_complete_coverage_and_real_losses_still_degrade() {
        // nw-959. A symlinked directory, a default-pruned directory and a
        // `.brainignore` match lose no note the operator wanted indexed, so
        // they are listed but are not a DEGRADED coverage loss. An oversized
        // note beside them is a real loss and still degrades, counted alone.
        use std::os::unix::fs::symlink;
        let (_dir, root) = make_vault(&[
            ("keep.md", "# Keep\n"),
            ("real/inner.md", "# Inner\n"),
            ("node_modules/pkg/readme.md", "# Pruned\n"),
            ("ignored.md", "# Ignored\n"),
        ]);
        symlink(root.join("real"), root.join("linked-dir")).unwrap();
        std::fs::write(root.join(".brainignore"), "ignored.md\n").unwrap();
        let db = root.join("scratch.lbug");
        let mut result = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &db,
            "default",
            "v",
            &[],
        )
        .unwrap();
        let paths: Vec<&str> = result
            .index
            .skipped
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        for expected in ["linked-dir", "node_modules", "ignored.md"] {
            assert!(paths.contains(&expected), "{expected} missing: {paths:?}");
        }
        assert!(
            !vault_coverage_degraded(&result.index.skipped),
            "{:?}",
            result.index.skipped
        );
        let summary = format_markdown_refresh_summary(&result);
        assert!(!summary.contains("Coverage DEGRADED"), "{summary}");
        assert!(
            summary.contains("Excluded by request: 1")
                && summary.contains("Not indexed by policy: 2 path(s)."),
            "{summary}"
        );
        for expected in ["linked-dir", "node_modules", "ignored.md"] {
            assert!(
                summary.contains(expected),
                "row {expected} listed: {summary}"
            );
        }

        result.index.skipped.push(SkippedFile::new(
            "large.md",
            SkipReasonCode::Oversized,
            "too large",
        ));
        assert!(vault_coverage_degraded(&result.index.skipped));
        let mixed = format_markdown_refresh_summary(&result);
        assert!(
            mixed.contains("Coverage DEGRADED: 1 note file(s) skipped.")
                && mixed.contains("Not indexed by policy: 2 path(s)."),
            "{mixed}"
        );
    }

    #[test]
    fn ignore_file_not_applied_row_degrades_coverage_and_is_not_policy() {
        // nw-959 judge ruling 2: an ignore file the walk could not apply means
        // the paths it meant to exclude may have been indexed, so the row is
        // a DEGRADED loss and never "Not indexed by policy".
        let (_dir, root) = make_vault(&[("keep.md", "# Keep\n")]);
        let db = root.join("scratch.lbug");
        let mut result = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &db,
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert!(result.index.skipped.is_empty());
        result.index.skipped.push(SkippedFile::new(
            ".gitignore",
            SkipReasonCode::Ignored,
            format!(
                "{}.gitignore` could not be applied (bad glob); the rule it carries is dropped",
                crate::index::IGNORE_FILE_ROW_PREFIX
            ),
        ));
        assert!(vault_coverage_degraded(&result.index.skipped));
        let summary = format_markdown_refresh_summary(&result);
        assert!(
            summary.contains("Coverage DEGRADED: 1 note file(s) skipped.")
                && !summary.contains("Not indexed by policy"),
            "{summary}"
        );
    }

    #[test]
    fn tags_create_nodes_and_edges() {
        let (_dir, root) = make_vault(&[
            (
                "a.md",
                "---\ntags: [project, status/active]\n---\n# A\n\nbody #inline-tag\n",
            ),
            ("b.md", "---\ntags: [project]\n---\n# B\n\n#shared\n"),
        ]);
        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        // 4 unique tag names: project, status/active, inline-tag, shared.
        assert_eq!(result.tags_count, 4);
        let tags = store.list_tags(None).unwrap();
        let names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect();
        for expected in ["project", "status/active", "inline-tag", "shared"] {
            assert!(
                names.contains(&expected),
                "missing tag '{expected}' in {names:?}"
            );
        }
    }

    // ── Taxonomy alias tests ───────────────────────────────────────────────

    #[test]
    fn load_taxonomy_aliases_from_frontmatter() {
        let (_dir, root) = make_vault(&[(
            "_taxonomy.md",
            "---\naliases:\n  Authentication: [Auth, AuthSvc]\n  Device Pairing: [Pairing]\n---\n",
        )]);
        let aliases = load_taxonomy_aliases(&root);
        assert!(
            aliases.contains_key("Authentication"),
            "missing Authentication"
        );
        let auth_aliases = &aliases["Authentication"];
        assert!(auth_aliases.contains(&"Auth".to_string()));
        assert!(auth_aliases.contains(&"AuthSvc".to_string()));
        let dp_aliases = &aliases["Device Pairing"];
        assert!(dp_aliases.contains(&"Pairing".to_string()));
    }

    #[test]
    fn load_taxonomy_aliases_from_inline_arrows() {
        let (_dir, root) = make_vault(&[(
            "taxonomy.md",
            "# Aliases\n\nAuth -> Authentication\nBT Pairing -> Device Pairing\n",
        )]);
        let aliases = load_taxonomy_aliases(&root);
        assert!(
            aliases.contains_key("Authentication"),
            "missing Authentication"
        );
        assert!(aliases["Authentication"].contains(&"Auth".to_string()));
        assert!(aliases["Device Pairing"].contains(&"BT Pairing".to_string()));
    }

    #[test]
    fn taxonomy_aliases_empty_when_no_file() {
        let (_dir, root) = make_vault(&[("note.md", "# Just a note\n")]);
        let aliases = load_taxonomy_aliases(&root);
        assert!(aliases.is_empty());
    }

    #[test]
    fn taxonomy_file_priority_underscore_first() {
        // Both `_taxonomy.md` and `taxonomy.md` present — `_taxonomy.md` wins.
        let (_dir, root) = make_vault(&[
            (
                "_taxonomy.md",
                "# From _taxonomy\n\nPrimary -> CanonicalA\n",
            ),
            (
                "taxonomy.md",
                "# From taxonomy\n\nSecondary -> CanonicalB\n",
            ),
        ]);
        let aliases = load_taxonomy_aliases(&root);
        // Only _taxonomy.md should be processed.
        assert!(aliases.contains_key("CanonicalA"));
        assert!(!aliases.contains_key("CanonicalB"));
    }

    // ── .brainignore tests ────────────────────────────────────────────────

    #[test]
    fn brainignore_excludes_backup_directory() {
        let (_dir, root) = make_vault(&[
            ("notes/real.md", "# Real Note\n\nContent.\n"),
            (
                "notes.backup.20260527/real.md",
                "# Backup Copy\n\nOld content.\n",
            ),
            (
                ".brainignore",
                "# Ignore backup directories\n*.backup.*/**\n",
            ),
        ]);

        let (result, store) =
            index_markdown_directory_in_memory(&root, "default", "test-vault").unwrap();
        assert_eq!(
            result.notes_count, 1,
            "only notes/real.md should be indexed"
        );
        let titles: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|n| n.title)
            .collect();
        assert!(
            titles.contains(&"Real Note".to_string()),
            "expected 'Real Note' in {titles:?}"
        );
        assert!(
            !titles.iter().any(|t| t == "Backup Copy"),
            "backup copy must not be indexed"
        );
    }

    #[test]
    fn brainignore_default_patterns_skip_obsidian_and_git() {
        // No .brainignore file — defaults should kick in.
        let (_dir, root) = make_vault(&[
            ("real.md", "# Real\n"),
            (".obsidian/workspace.md", "# Obsidian internal\n"),
            (".git/notes.md", "# Git internal\n"),
            ("node_modules/pkg/readme.md", "# Package readme\n"),
        ]);

        let (result, _) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert_eq!(result.notes_count, 1, "only real.md should be indexed");
    }

    #[test]
    fn brainignore_custom_file_overrides_defaults() {
        // A .brainignore file with only "drafts/**" means .obsidian is NOT
        // excluded by the brainignore layer (the SKIP_DIRS walker filter
        // still blocks it, but brainignore itself doesn't).
        let (_dir, root) = make_vault(&[
            ("real.md", "# Real\n"),
            ("drafts/wip.md", "# WIP\n"),
            (".brainignore", "drafts/**\n"),
        ]);

        let (result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let titles: Vec<String> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .map(|n| n.title)
            .collect();
        assert!(titles.contains(&"Real".to_string()));
        assert!(
            !titles.contains(&"WIP".to_string()),
            "drafts/wip.md should be excluded by .brainignore"
        );
        assert_eq!(result.notes_count, 1);
    }

    #[test]
    fn bare_repo_markdown_not_skipped_by_mtime() {
        use crate::content_reader::ContentReader;
        use std::path::{Path, PathBuf};

        struct MockBareReader;
        impl ContentReader for MockBareReader {
            fn read_file(&self, _rel_path: &Path) -> anyhow::Result<String> {
                Ok("# Test Note\n\nSome content.".to_string())
            }
            fn list_files(&self) -> anyhow::Result<Vec<PathBuf>> {
                Ok(vec![PathBuf::from("notes/test.md")])
            }
            fn file_meta_nanos(&self, _rel_path: &Path) -> anyhow::Result<Option<(u64, u64)>> {
                Ok(None)
            }
            fn root(&self) -> &Path {
                Path::new("/fake/bare")
            }
            fn version_id(&self) -> &str {
                "abc123"
            }
        }

        let reader = MockBareReader;
        let files = reader.list_files().unwrap();
        assert_eq!(files.len(), 1);
        let meta = reader.file_meta_nanos(&files[0]).unwrap();
        assert!(meta.is_none());
        let content = reader.read_file(&files[0]).unwrap();
        assert!(content.contains("# Test Note"));
    }

    /// Create a source repo with `files`, commit, and clone it as a bare repo.
    /// Returns `(tempdir, bare_path, head_sha)`. Mirrors the helper used by the
    /// `GitBareReader` tests in `content_reader.rs`.
    fn setup_bare_repo(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf, String) {
        use std::process::Command;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src_repo");
        fs::create_dir_all(&src).unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@test.com"],
            vec!["config", "user.name", "Test"],
        ] {
            Command::new("git")
                .args(&args)
                .current_dir(&src)
                .output()
                .unwrap();
        }
        for (path, content) in files {
            let full = src.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, content).unwrap();
        }
        Command::new("git")
            .args(["add", "."])
            .current_dir(&src)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&src)
            .output()
            .unwrap();

        let bare = tmp.path().join("repo.git");
        Command::new("git")
            .args([
                "clone",
                "--bare",
                &src.display().to_string(),
                &bare.display().to_string(),
            ])
            .output()
            .unwrap();
        let sha_out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&bare)
            .output()
            .unwrap();
        let sha = String::from_utf8(sha_out.stdout)
            .unwrap()
            .trim()
            .to_string();
        (tmp, bare, sha)
    }

    /// The worker's vault path: indexing a `type = "vault"` repo runs the
    /// markdown indexer over a bare clone, producing Note/Section nodes rather
    /// than code symbols. The bare clone has no on-disk `.brainignore`, which
    /// `index_markdown_with_reader` must tolerate.
    /// A writer that advances the graph every time the refresh reaches its gate
    /// must not keep the refresh rescanning forever: after the bounded number of
    /// rescans it fails with a named error instead of livelocking.
    #[test]
    fn full_vault_gives_up_after_bounded_rescans_under_a_continuously_busy_writer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "# A").unwrap();
        let reader = filesystem_note_reader(&root, crate::index_limits::NoteLimits::default());
        let store = GraphStore::in_memory().unwrap();
        let ignore = crate::brainignore::load_brain_ignore(&root, &[]).unwrap();
        let mut gate_acquisitions = 0u32;
        let error = match index_into_store_with_write_gate(
            &reader,
            &store,
            "test",
            "vault",
            &ignore,
            None,
            || {
                gate_acquisitions += 1;
                // Another writer lands between the off-gate scan and this gate
                // every single time.
                store.bump_graph_generation();
                Ok(())
            },
        ) {
            Ok(result) => panic!(
                "a continuously busy writer must bound the rescans, but the refresh published {} notes",
                result.index.notes_count
            ),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("could not publish after"),
            "error must name the bounded rescans: {message}"
        );
        assert_eq!(
            gate_acquisitions,
            1 + MAX_FULL_REFRESH_RESCANS,
            "one initial attempt plus the bounded rescans"
        );
    }

    #[test]
    fn full_vault_revalidates_a_watcher_completed_before_gate_acquisition() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("edit.md"), "# Before").unwrap();
        std::fs::write(root.join("remove.md"), "# Removed").unwrap();
        let reader = filesystem_note_reader(&root, crate::index_limits::NoteLimits::default());
        let store = GraphStore::in_memory().unwrap();
        let ignore = crate::brainignore::load_brain_ignore(&root, &[]).unwrap();
        let mut first_gate = true;
        let result = index_into_store_with_write_gate(
            &reader,
            &store,
            "test",
            "vault",
            &ignore,
            None,
            || {
                if first_gate {
                    first_gate = false;
                    // The batch wins the gate, finishes, AND releases its
                    // publication before this full index acquires either.
                    let watcher = store.acquire_index_publication_lease()?;
                    std::fs::write(root.join("edit.md"), "# After")?;
                    std::fs::remove_file(root.join("remove.md"))?;
                    std::fs::write(root.join("add.md"), "# Added")?;
                    drop(watcher);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.index.notes_count, 2);
        let notes = store.list_notes(None).unwrap();
        assert!(notes.iter().any(|note| note.title == "After"));
        assert!(notes.iter().any(|note| note.file_path == "add.md"));
        assert!(notes.iter().all(|note| note.file_path != "remove.md"));
    }

    #[test]
    fn full_vault_index_yields_and_rescans_after_watcher_publication() {
        use std::sync::{Arc, Barrier, Mutex, mpsc};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "# Before\n\nold body").unwrap();
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let gate = Arc::new(Mutex::new(()));
        let ready = Arc::new(Barrier::new(2));
        let (gated_tx, gated_rx) = mpsc::channel();
        let watcher = {
            let store = Arc::clone(&store);
            let gate = Arc::clone(&gate);
            let ready = Arc::clone(&ready);
            let root = root.clone();
            std::thread::spawn(move || {
                let publication = store.acquire_index_publication_lease().unwrap();
                ready.wait();
                gated_rx.recv().unwrap();
                let _gate = gate.lock().unwrap();
                std::fs::write(root.join("a.md"), "# After\n\nnew body").unwrap();
                std::fs::write(root.join("b.md"), "# Added during yield").unwrap();
                drop(publication);
            })
        };
        ready.wait();
        let (done_tx, done_rx) = mpsc::channel();
        let index_store = Arc::clone(&store);
        std::thread::spawn(move || {
            let reader = filesystem_note_reader(&root, crate::index_limits::NoteLimits::default());
            let mut first = true;
            let result = index_into_store_with_write_gate(
                &reader,
                &index_store,
                "test",
                "vault",
                &crate::brainignore::load_brain_ignore(&root, &[]).unwrap(),
                None,
                || {
                    let guard = gate.lock().unwrap();
                    if first {
                        first = false;
                        gated_tx.send(()).unwrap();
                    }
                    Ok(guard)
                },
            );
            done_tx
                .send(result.map(|result| result.index.notes_count))
                .unwrap();
        });
        assert_eq!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
                .unwrap(),
            2
        );
        watcher.join().unwrap();
        let notes = store.list_notes(None).unwrap();
        assert!(notes.iter().any(|note| note.title == "After"));
        assert!(notes.iter().any(|note| note.file_path == "b.md"));
    }

    #[test]
    fn index_markdown_with_reader_over_bare_clone_makes_notes() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("README.md", "# Readme\n\nProject overview.\n"),
            ("docs/guide.md", "# Guide\n\n## Setup\n\ninstall steps\n"),
            // A non-markdown source file that must NOT become a code symbol.
            ("src/lib.rs", "pub fn greet() -> &'static str { \"hi\" }"),
        ]);

        let reader = crate::content_reader::GitBareReader::new(&bare, &sha);
        let store = GraphStore::in_memory().unwrap();
        let result =
            index_markdown_with_reader(&reader, &store, "test-instance", "vault-repo").unwrap();

        // Markdown nodes were produced.
        assert_eq!(result.notes_count, 2, "both .md files should be indexed");
        assert!(result.headings_count >= 2);
        assert!(result.sections_count >= 2);
        assert!(store.count_notes().unwrap() >= 2);
        assert!(store.count_sections().unwrap() >= 2);

        // Crucially, the markdown path indexes no code symbols — the .rs file
        // is ignored by the markdown indexer.
        assert_eq!(
            store.count_symbols().unwrap(),
            0,
            "vault indexing must not produce code symbols"
        );
    }

    /// nw-684 review: server mode indexes a vault from a bare clone, and
    /// `load_brain_ignore(reader.root())` read the FILESYSTEM at the bare
    /// path -- always NotFound -- so a committed `.brainignore` was never
    /// honoured and the notes it excluded were indexed. Both reader entry
    /// points must read it from the committed tree.
    #[test]
    fn bare_clone_honours_a_committed_brainignore() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            (".brainignore", "secret.md\n"),
            ("secret.md", "# Secret\n\ncredentials\n"),
            ("ok.md", "# Ok\n\npublic\n"),
        ]);
        let reader = crate::content_reader::GitBareReader::new(&bare, &sha);
        let paths = |store: &GraphStore| -> Vec<String> {
            let mut paths: Vec<String> = store
                .list_notes(None)
                .unwrap()
                .into_iter()
                .map(|note| note.file_path)
                .collect();
            paths.sort();
            paths
        };

        let store = GraphStore::in_memory().unwrap();
        index_markdown_with_reader(&reader, &store, "test-instance", "vault-repo").unwrap();
        assert_eq!(paths(&store), vec!["ok.md".to_string()], "ungated route");

        let store = GraphStore::in_memory().unwrap();
        index_markdown_with_reader_and_write_gate(
            &reader,
            &store,
            "test-instance",
            "vault-repo",
            &sha,
            || Ok::<_, anyhow::Error>(()),
        )
        .unwrap();
        assert_eq!(paths(&store), vec!["ok.md".to_string()], "gated route");
    }

    /// nw-684 review: a committed `.brainignore` the reader cannot read (here
    /// a directory, not a file) fails both reader routes closed, naming the
    /// file, before anything is written.
    #[test]
    fn bare_clone_brainignore_that_cannot_be_read_fails_closed() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            (".brainignore/keep.md", "# Keep\n"),
            ("secret.md", "# Secret\n\ncredentials\n"),
        ]);
        let reader = crate::content_reader::GitBareReader::new(&bare, &sha);
        let store = GraphStore::in_memory().unwrap();
        let ungated =
            index_markdown_with_reader(&reader, &store, "test-instance", "vault-repo").map(|_| ());
        let gated = index_markdown_with_reader_and_write_gate(
            &reader,
            &store,
            "test-instance",
            "vault-repo",
            &sha,
            || Ok::<_, anyhow::Error>(()),
        )
        .map(|_| ());
        for (route, result) in [("ungated", ungated), ("gated", gated)] {
            let message = format!("{:#}", result.expect_err(route));
            assert!(message.contains(".brainignore"), "{route}: {message}");
        }
        assert_eq!(store.count_notes().unwrap(), 0);
    }

    /// nw-003: the gated vault entry point must upsert a `Repo` node carrying
    /// the indexed SHA, and re-indexing must update it in place (insert when
    /// absent, update when present — mirroring the code path). Without this the
    /// worker's `remote_sha == indexed_sha` short-circuit never fires for vault
    /// repos.
    #[test]
    fn gated_vault_index_records_repo_indexed_sha() {
        let (_tmp, bare, sha) = setup_bare_repo(&[("README.md", "# Readme\n\nbody\n")]);
        let reader = crate::content_reader::GitBareReader::new(&bare, &sha);
        let store = GraphStore::in_memory().unwrap();

        // The write gate is acquired exactly once and only for the commit phase.
        let gate_calls = std::cell::Cell::new(0u32);
        index_markdown_with_reader_and_write_gate(
            &reader,
            &store,
            "test-instance",
            "vault-repo",
            &sha,
            || {
                gate_calls.set(gate_calls.get() + 1);
                Ok::<_, anyhow::Error>(())
            },
        )
        .unwrap();
        assert_eq!(gate_calls.get(), 1, "write gate acquired exactly once");

        let r_uid = repo_uid("test-instance", "vault-repo");
        let repo = store
            .lookup_repo(&r_uid)
            .unwrap()
            .expect("vault index must upsert a Repo node carrying the SHA");
        assert_eq!(
            repo.indexed_sha, sha,
            "indexed_sha must equal the indexed remote SHA"
        );

        // Re-index at the same SHA: the existing Repo row is updated in place
        // (the helper's update branch), still resolving to the same SHA.
        index_markdown_with_reader_and_write_gate(
            &reader,
            &store,
            "test-instance",
            "vault-repo",
            &sha,
            || Ok::<_, anyhow::Error>(()),
        )
        .unwrap();
        let repo = store.lookup_repo(&r_uid).unwrap().unwrap();
        assert_eq!(repo.indexed_sha, sha);
    }

    /// nw-006: every store write — including the Vault upsert, which previously
    /// ran at the top of `index_into_store` before the parse — now happens
    /// inside the gated region. A failing write gate must therefore leave the
    /// store completely untouched: no Vault node, no notes, no Repo SHA.
    #[test]
    fn gated_vault_index_commits_nothing_when_write_gate_fails() {
        let (_tmp, bare, sha) = setup_bare_repo(&[
            ("README.md", "# Readme\n\nbody\n"),
            ("docs/guide.md", "# Guide\n\n## Setup\n\nsteps\n"),
        ]);
        let reader = crate::content_reader::GitBareReader::new(&bare, &sha);
        let store = GraphStore::in_memory().unwrap();

        let result = index_markdown_with_reader_and_write_gate(
            &reader,
            &store,
            "test-instance",
            "vault-repo",
            &sha,
            || Err::<(), _>(anyhow::anyhow!("simulated job cancellation")),
        );

        assert!(
            result.is_err(),
            "a failing write gate must propagate as an error"
        );
        // The Vault node is upserted under the gate, so it must not exist.
        let v_uid = vault_uid("test-instance", &reader.root().to_string_lossy());
        assert!(
            store.lookup_vault(&v_uid).is_err(),
            "no Vault node may be committed when the gate fails"
        );
        assert_eq!(
            store.count_notes().unwrap(),
            0,
            "no notes committed when the gate fails"
        );
        let r_uid = repo_uid("test-instance", "vault-repo");
        assert!(
            store.lookup_repo(&r_uid).unwrap().is_none(),
            "no Repo SHA recorded when the gate fails"
        );
    }

    /// nw-815: the CPU throttle may sleep, so the vault index must never
    /// consult it while the write gate is held. Per-note parse checks and the
    /// write-headroom reserve all happen before the gate is acquired.
    /// Mirrors the code-path test in `index.rs`.
    #[test]
    fn vault_cpu_throttle_is_not_consulted_while_the_write_gate_is_held() {
        struct Probe {
            throttle: &'static crate::cpu_throttle::CpuThrottle,
            events: std::sync::Arc<std::sync::Mutex<Vec<(&'static str, usize)>>>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                let checks = crate::cpu_throttle::test_seam::checks(self.throttle);
                self.events.lock().unwrap().push(("release", checks));
            }
        }

        let files = [
            ("README.md", "# Readme\n\nbody\n"),
            ("docs/guide.md", "# Guide\n\n## Setup\n\nsteps\n"),
            ("docs/other.md", "# Other\n\nmore\n"),
        ];
        let note_count = files.len();
        let (_tmp, bare, sha) = setup_bare_repo(&files);
        let reader = crate::content_reader::GitBareReader::new(&bare, &sha);
        let store = GraphStore::in_memory().unwrap();

        // The index entry point fetches `CpuThrottle::global()` on this
        // thread, so it gets this (disabled, counting) throttle.
        let throttle = crate::cpu_throttle::test_seam::install_counting_throttle();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        index_markdown_with_reader_and_write_gate(
            &reader,
            &store,
            "test-instance",
            "vault-repo",
            &sha,
            || {
                let checks = crate::cpu_throttle::test_seam::checks(throttle);
                events.lock().unwrap().push(("acquire", checks));
                Ok::<_, anyhow::Error>(Probe {
                    throttle,
                    events: std::sync::Arc::clone(&events),
                })
            },
        )
        .unwrap();

        let events = events.lock().unwrap().clone();
        let acquired = events.iter().find(|(e, _)| *e == "acquire").unwrap().1;
        let released = events
            .iter()
            .rev()
            .find(|(e, _)| *e == "release")
            .unwrap()
            .1;
        // One check per parsed note plus the write-headroom reserve, all
        // before the gate.
        assert!(
            acquired > note_count,
            "parse checks and the write-headroom reserve must happen before the gate: {events:?}"
        );
        assert_eq!(
            acquired, released,
            "the throttle was consulted while the write gate was held: {events:?}"
        );
    }

    /// Shared rig for the nw-977 cancellation tests: a small vault, a counting
    /// write-gate closure, and a cancel flag.
    struct CancelRig {
        _dir: tempfile::TempDir,
        root: std::path::PathBuf,
        store: GraphStore,
        cancel: std::sync::Arc<AtomicBool>,
        gate_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl CancelRig {
        fn new() -> Self {
            let (dir, root) = make_vault(&[
                ("a.md", "# A\n\nalpha\n"),
                ("b.md", "# B\n\nbeta\n"),
                ("c.md", "# C\n\ngamma\n"),
            ]);
            Self {
                _dir: dir,
                root,
                store: GraphStore::in_memory().unwrap(),
                cancel: std::sync::Arc::new(AtomicBool::new(false)),
                gate_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        /// Run the cancellable entry point. `on_gate` runs when the write gate
        /// is acquired (the closure the daemon supplies).
        fn run(
            &self,
            on_gate: impl Fn() + 'static,
        ) -> Result<MarkdownRefreshResult, anyhow::Error> {
            let gate_calls = std::sync::Arc::clone(&self.gate_calls);
            index_markdown_directory_with_store_and_write_gate_cancellable(
                &self.store,
                &self.root,
                std::path::Path::new(""),
                "test-instance",
                "v",
                &[],
                crate::index_limits::NoteLimits::default(),
                Some(self.cancel.as_ref()),
                move || {
                    gate_calls.fetch_add(1, Ordering::SeqCst);
                    on_gate();
                    Ok::<_, anyhow::Error>(())
                },
            )
        }

        fn gate_calls(&self) -> usize {
            self.gate_calls.load(Ordering::SeqCst)
        }

        fn assert_untouched(&self) {
            assert_eq!(self.store.count_notes().unwrap(), 0, "no note was written");
            assert!(
                self.store
                    .lookup_vault(&vault_uid(
                        "test-instance",
                        &self.root.canonicalize().unwrap().to_string_lossy()
                    ))
                    .is_err(),
                "no Vault node was registered"
            );
            assert_eq!(self.gate_calls(), 0, "the write gate was never taken");
        }
    }

    fn assert_cancelled(result: Result<MarkdownRefreshResult, anyhow::Error>) {
        let Err(error) = result else {
            panic!("a cancelled vault index must not succeed");
        };
        assert!(
            error.downcast_ref::<VaultIndexCancelled>().is_some(),
            "expected the typed cancellation error, got: {error:#}"
        );
    }

    /// nw-977: a cancel that lands while a parse-phase throttle wait is in
    /// progress ends the wait, stops the run and writes nothing. Before the
    /// fix the parse check ignored the flag, ran every wait out and committed.
    #[test]
    fn vault_cancelled_during_a_parse_throttle_wait_writes_nothing() {
        let rig = CancelRig::new();
        let flag = std::sync::Arc::clone(&rig.cancel);
        let sleeps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slept = std::sync::Arc::clone(&sleeps);
        // 100 s billed against a 72 s budget: every parse check must wait.
        crate::cpu_throttle::test_seam::install_budget_throttle(
            std::time::Duration::from_secs(100),
            move |_| {
                slept.fetch_add(1, Ordering::SeqCst);
                flag.store(true, Ordering::SeqCst);
            },
        );
        assert_cancelled(rig.run(|| {}));
        rig.assert_untouched();
        // Bounded: the wait ended on the flag instead of running its full
        // 190 s (760 slices) out for every note.
        assert!(
            sleeps.load(Ordering::SeqCst) <= 4,
            "waits must end once the flag is set, slept {} times",
            sleeps.load(Ordering::SeqCst)
        );
    }

    /// nw-977: the same for the write-headroom reserve wait, which sits
    /// directly in front of the write gate. 60 s billed: under the parse
    /// budget (72 s) but over the reserve limit (52 s), so only the reserve
    /// waits.
    #[test]
    fn vault_cancelled_during_the_write_headroom_wait_writes_nothing() {
        let rig = CancelRig::new();
        let flag = std::sync::Arc::clone(&rig.cancel);
        let sleeps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slept = std::sync::Arc::clone(&sleeps);
        crate::cpu_throttle::test_seam::install_budget_throttle(
            std::time::Duration::from_secs(60),
            move |_| {
                slept.fetch_add(1, Ordering::SeqCst);
                flag.store(true, Ordering::SeqCst);
            },
        );
        assert_cancelled(rig.run(|| {}));
        assert_eq!(
            sleeps.load(Ordering::SeqCst),
            1,
            "only the reserve waited, and it ended on the flag"
        );
        rig.assert_untouched();
    }

    /// nw-1018: a cancel that lands while the vault index is parked behind
    /// another publisher ends the wait and the run, before that publisher lets
    /// go, and writes nothing.
    #[test]
    fn vault_cancelled_while_waiting_for_another_publisher_returns_before_it_releases() {
        let rig = CancelRig::new();
        let lease = rig
            .store
            .try_acquire_index_publication_lease()
            .unwrap()
            .expect("the test takes publication first");
        let generation = rig.store.graph_generation();
        let finished_before_release = std::thread::scope(|scope| {
            let runner = scope.spawn(|| rig.run(|| {}));
            scope.spawn(|| {
                assert!(
                    rig.store
                        .wait_for_index_publication_waiters(1, std::time::Duration::from_secs(60)),
                    "the vault index parks behind the owner"
                );
                rig.cancel.store(true, Ordering::SeqCst);
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !runner.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let finished = runner.is_finished();
            drop(lease);
            assert_cancelled(runner.join().unwrap());
            finished
        });
        assert!(
            finished_before_release,
            "the cancelled index stayed parked until the other publisher released"
        );
        assert_eq!(rig.store.graph_generation(), generation);
        assert_eq!(rig.store.count_notes().unwrap(), 0, "no note was written");
        assert_eq!(rig.store.index_publication_waiter_count(), 0);
    }

    /// nw-1018: the unreadable-directory route waits for the publication
    /// lease on its own path; a cancel ends that wait too, and the error says
    /// nothing was published.
    #[cfg(unix)]
    #[test]
    fn unreadable_directory_route_cancelled_while_waiting_returns_before_the_owner_releases() {
        if running_as_root() {
            return;
        }
        let rig = CancelRig::new();
        std::fs::create_dir(rig.root.join("locked")).unwrap();
        std::fs::write(rig.root.join("locked").join("d.md"), "# D\n\ndelta\n").unwrap();
        assert!(rig.run(|| {}).is_ok(), "precondition: the vault is indexed");
        let notes = rig.store.count_notes().unwrap();
        let _restore = lock_dir(&rig.root.join("locked"));
        let lease = rig
            .store
            .try_acquire_index_publication_lease()
            .unwrap()
            .expect("the test takes publication first");
        let finished_before_release = std::thread::scope(|scope| {
            let runner = scope.spawn(|| rig.run(|| {}));
            scope.spawn(|| {
                assert!(
                    rig.store
                        .wait_for_index_publication_waiters(1, std::time::Duration::from_secs(60)),
                    "the vault index parks behind the owner"
                );
                rig.cancel.store(true, Ordering::SeqCst);
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !runner.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let finished = runner.is_finished();
            drop(lease);
            let outcome = runner.join().unwrap();
            if let Err(error) = &outcome {
                assert!(
                    error.to_string().contains("before publishing"),
                    "the error names what was skipped: {error:#}"
                );
            }
            assert_cancelled(outcome);
            finished
        });
        assert!(
            finished_before_release,
            "the cancelled index stayed parked until the other publisher released"
        );
        assert_eq!(rig.store.count_notes().unwrap(), notes, "no note changed");
        assert_eq!(rig.store.index_publication_waiter_count(), 0);
    }

    /// nw-977: a flag already set when the run starts does no parse work and
    /// never reaches the gate.
    #[test]
    fn vault_with_a_flag_already_set_does_no_work_and_never_takes_the_gate() {
        let rig = CancelRig::new();
        let throttle = crate::cpu_throttle::test_seam::install_counting_throttle();
        rig.cancel.store(true, Ordering::SeqCst);
        assert_cancelled(rig.run(|| {}));
        rig.assert_untouched();
        // The reserve is never reached, so the run stopped at or before the
        // post-parse barrier.
        assert!(
            crate::cpu_throttle::test_seam::checks(throttle) <= 3,
            "a cancelled run must not keep consulting the throttle"
        );
    }

    /// nw-977 control: the flag is NOT consulted once the gate is held. A
    /// cancel that arrives as the gate is acquired lets the publication run to
    /// completion and commit.
    #[test]
    fn vault_cancel_after_the_write_gate_is_taken_does_not_abort_the_write() {
        let rig = CancelRig::new();
        crate::cpu_throttle::test_seam::install_counting_throttle();
        let flag = std::sync::Arc::clone(&rig.cancel);
        let result = rig.run(move || flag.store(true, Ordering::SeqCst));
        let Ok(result) = result else {
            panic!("a started publication must complete");
        };
        assert_eq!(result.index.notes_count, 3);
        assert_eq!(rig.store.count_notes().unwrap(), 3);
        assert!(rig.gate_calls() >= 1);
    }

    /// nw-977 control: an unset flag with the budget disabled completes.
    #[test]
    fn vault_with_an_unset_flag_and_no_budget_completes() {
        let rig = CancelRig::new();
        crate::cpu_throttle::test_seam::install_counting_throttle();
        let result = rig.run(|| {}).unwrap();
        assert_eq!(result.index.notes_count, 3);
        assert_eq!(rig.store.count_notes().unwrap(), 3);
    }

    /// nw-977 control: an opted-in budget with headroom, flag unset, completes
    /// without waiting.
    #[test]
    fn vault_with_an_unset_flag_under_an_opted_in_budget_completes() {
        let rig = CancelRig::new();
        let sleeps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slept = std::sync::Arc::clone(&sleeps);
        crate::cpu_throttle::test_seam::install_budget_throttle(
            std::time::Duration::from_secs(1),
            move |_| {
                slept.fetch_add(1, Ordering::SeqCst);
            },
        );
        let result = rig.run(|| {}).unwrap();
        assert_eq!(result.index.notes_count, 3);
        assert_eq!(sleeps.load(Ordering::SeqCst), 0);
    }

    /// nw-977 control: shutdown's `interrupt_waits` still releases a saturated
    /// wait, and (flag unset) the run then completes unthrottled.
    #[test]
    fn vault_shutdown_interrupt_still_releases_waits_and_the_run_completes() {
        let rig = CancelRig::new();
        let throttle = crate::cpu_throttle::test_seam::install_budget_throttle(
            std::time::Duration::from_secs(100),
            |_| {},
        );
        throttle.interrupt_waits();
        let result = rig.run(|| {}).unwrap();
        assert_eq!(result.index.notes_count, 3);
    }

    /// A full vault index must advance the graph generation, mirroring
    /// the code path (`index.rs`). Without the bump the trigram posting
    /// table's staleness check is blind to vault mutations.
    #[test]
    fn full_vault_index_advances_graph_generation() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nalpha body\n")]);
        let (_result, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        assert!(
            store.graph_generation() > 0,
            "vault indexing must advance the graph generation"
        );
    }

    #[test]
    fn direct_and_daemon_refresh_entry_points_report_committed_delete_counts_equally() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nalpha\n"), ("b.md", "# B\n\nbeta\n")]);
        let temp = tempfile::tempdir().unwrap();
        let direct_db = temp.path().join("direct.lbug");
        let daemon_db = temp.path().join("daemon.lbug");

        let direct_first = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &direct_db,
            "default",
            "vault",
            &[],
        )
        .unwrap();
        let daemon_store = GraphStore::open_or_create(&daemon_db).unwrap();
        let daemon_first = index_markdown_directory_with_store_and_deletion_count(
            &daemon_store,
            &root,
            &daemon_db,
            "default",
            "vault",
            &[],
        )
        .unwrap();
        assert_eq!(direct_first.notes_deleted, 0);
        assert_eq!(daemon_first.notes_deleted, 0);

        let direct_unchanged = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &direct_db,
            "default",
            "vault",
            &[],
        )
        .unwrap();
        let daemon_unchanged = index_markdown_directory_with_store_and_deletion_count(
            &daemon_store,
            &root,
            &daemon_db,
            "default",
            "vault",
            &[],
        )
        .unwrap();
        assert_eq!(direct_unchanged.notes_deleted, 2);
        assert_eq!(daemon_unchanged.notes_deleted, 2);
        assert_eq!(
            format_markdown_refresh_summary(&direct_unchanged),
            format_markdown_refresh_summary(&daemon_unchanged)
        );

        fs::remove_file(root.join("a.md")).unwrap();
        fs::write(root.join("b.md"), "# B changed\n\nnew beta\n").unwrap();
        fs::write(root.join("c.md"), "# C\n\ngamma\n").unwrap();
        let direct_changed = index_markdown_directory_with_ignore_and_deletion_count(
            &root,
            &direct_db,
            "default",
            "vault",
            &[],
        )
        .unwrap();
        let daemon_changed = index_markdown_directory_with_store_and_deletion_count(
            &daemon_store,
            &root,
            &daemon_db,
            "default",
            "vault",
            &[],
        )
        .unwrap();
        assert_eq!(direct_changed.notes_deleted, 2);
        assert_eq!(direct_changed.index.notes_count, 2);
        assert_eq!(daemon_changed.notes_deleted, 2);
        assert_eq!(daemon_changed.index.notes_count, 2);
        assert_eq!(
            format_markdown_refresh_summary(&direct_changed),
            format_markdown_refresh_summary(&daemon_changed)
        );
        assert_eq!(
            format_markdown_refresh_summary(&direct_changed),
            "Refreshed vault 'vault': dropped 2 stale note(s), reindexed 2 note(s), \
             2 heading(s), 2 section(s), 0 tag(s), 0 wikilink edge(s), \
             0 unresolved link occurrence(s) across 0 distinct target(s)."
        );
    }

    /// An in-place vault edit (delete + recreate of the same sections)
    /// keeps the candidate-node count identical, so the generation bump is the
    /// ONLY signal that stales the trigram posting table. Re-indexing into the
    /// same store after such an edit must advance the generation while the
    /// node counts stay put.
    #[test]
    fn vault_reindex_after_in_place_edit_advances_generation_with_unchanged_counts() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nalpha body\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]).unwrap();
        let g1 = store.graph_generation();
        let counts1 = (
            store.count_notes().unwrap(),
            store.count_sections().unwrap(),
        );

        // In-place edit: same heading structure, different body text — the
        // section is deleted and recreated, so node counts are unchanged.
        fs::write(root.join("a.md"), "# A\n\nbeta body rewritten\n").unwrap();
        index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]).unwrap();

        assert_eq!(
            (
                store.count_notes().unwrap(),
                store.count_sections().unwrap()
            ),
            counts1,
            "an in-place edit must not change the candidate-node count"
        );
        assert!(
            store.graph_generation() > g1,
            "an in-place vault edit must still advance the graph generation"
        );
    }

    /// The incremental (`--since`) refresh path must advance AND persist
    /// the graph generation, so a later process (or the daemon) observes the
    /// bump and distrusts the stale trigram postings.
    #[test]
    fn since_threshold_still_matches_a_coarse_granularity_mtime() {
        // A filesystem whose mtime granularity is coarser than the caller's
        // clock stamps a write performed AFTER `since` with a value slightly
        // BEFORE it. On Linux the VFS stamps mtime from a clock updated once
        // per jiffy, so this is the normal case there, not an exotic one — and
        // it is invisible on APFS, where mtimes are per-write precise.
        //
        // Comparing exact nanoseconds on both sides silently skipped such a
        // note. Flooring the threshold to the second restores the inclusive
        // window the seconds-based comparison always had.
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nalpha body\n")]);
        let db_path = root.join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();

        let note = root.join("a.md");
        fs::write(&note, "# A\n\nbeta body rewritten\n").unwrap();

        // `since` is captured with full precision AFTER the write...
        let since = std::time::SystemTime::now();
        // ...and the filesystem reports the write floored to its second, i.e.
        // BEFORE `since`. Exactly the coarse-granularity case.
        let coarse = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(
                since
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            );
        let handle = fs::OpenOptions::new().write(true).open(&note).unwrap();
        handle
            .set_times(fs::FileTimes::new().set_modified(coarse))
            .unwrap();

        let res = index_markdown_directory_since(&root, &db_path, "default", "v", since).unwrap();
        assert_eq!(
            res.notes_updated, 1,
            "a note written after `since` must not be skipped because the \
             filesystem reported its mtime at coarser granularity"
        );
    }

    /// nw-653: a note the graph has NEVER held is not "unchanged" merely
    /// because its mtime predates `since`. The live repro: notes created while
    /// the vault watcher was wedged were never ingested, and every later
    /// cutoff sat past their mtime, so an mtime-only filter skipped them
    /// forever.
    #[test]
    fn since_refresh_ingests_a_never_indexed_note_older_than_since() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\nalpha body\n"),
            (".brainignore", "ignored.md\n"),
        ]);
        let db_path = root.join("brain.lbug");
        index_markdown_directory(&root, &db_path, "default", "v").unwrap();

        // Created after the full index, but the refresh cutoff has already
        // advanced past it — exactly the state a lost create event leaves.
        fs::write(root.join("missed.md"), "# Missed\n\ncreated in the gap\n").unwrap();
        fs::write(root.join("ignored.md"), "# Ignored\n\nstays out\n").unwrap();
        let since = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);

        let res = index_markdown_directory_since(&root, &db_path, "default", "v", since).unwrap();
        let store = GraphStore::open_or_create(&db_path).unwrap();
        let v_uid = vault_uid(
            "default",
            &std::fs::canonicalize(&root).unwrap().to_string_lossy(),
        );
        let paths: HashSet<String> = store
            .list_notes(Some(&v_uid))
            .unwrap()
            .into_iter()
            .map(|note| note.file_path)
            .collect();
        assert!(
            paths.contains("missed.md"),
            "an eligible on-disk note absent from the graph must be ingested \
             regardless of mtime: {paths:?}"
        );
        // Counterweights: the already-indexed, unchanged note is not
        // re-parsed (only the missing note counts as updated), and a
        // brainignored note stays out.
        assert_eq!(res.notes_updated, 1, "only the missing note is ingested");
        assert!(
            !paths.contains("ignored.md"),
            "brainignore must still apply"
        );
    }

    #[test]
    fn since_refresh_advances_and_persists_generation_on_in_place_edit() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nalpha body\n")]);
        let db_path = root.join("brain.lbug");

        index_markdown_directory(&root, &db_path, "default", "v").unwrap();
        let g1 = {
            let store = GraphStore::open_or_create(&db_path).unwrap();
            store.graph_generation()
        };
        assert!(
            g1 > 0,
            "the full index must persist a non-zero generation to the sidecar"
        );

        // In-place edit; since=UNIX_EPOCH processes every file regardless of
        // mtime granularity.
        fs::write(root.join("a.md"), "# A\n\nbeta body rewritten\n").unwrap();
        let res = index_markdown_directory_since(
            &root,
            &db_path,
            "default",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        assert_eq!(res.notes_updated, 1, "the edited note must be reindexed");

        let g2 = {
            let store = GraphStore::open_or_create(&db_path).unwrap();
            store.graph_generation()
        };
        assert!(
            g2 > g1,
            "the since refresh must advance and persist the graph generation ({g1} -> {g2})"
        );
    }

    #[test]
    fn vault_refreshes_invalidate_live_and_durable_pagerank() {
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nalpha body\n")]);
        let db_path = root.join("brain.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        index_markdown_directory_with_store(&store, &root, &db_path, "default", "v", &[]).unwrap();
        store
            .compute_pagerank(
                nestweaver_store::ranking::PAGERANK_DAMPING,
                nestweaver_store::ranking::PAGERANK_ITERATIONS,
                &nestweaver_store::ranking::GraphScope::unified(),
            )
            .unwrap();
        let pagerank_path = crate::sidecar_path(&db_path, ".pagerank.json");
        store.save_pagerank_cache(&pagerank_path).unwrap();
        let computed_before = store.pagerank_generation();
        assert!(pagerank_path.exists());

        fs::write(root.join("a.md"), "# A\n\nbeta body rewritten\n").unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "default",
            "v",
            std::time::UNIX_EPOCH,
            &[],
        )
        .unwrap();

        assert_eq!(
            result.publication.disposition,
            crate::manifest::GraphMutationPublicationDisposition::CommittedComplete
        );
        assert!(
            !pagerank_path.exists(),
            "the pre-refresh PageRank envelope must be retired"
        );
        let _ = store.pagerank_scores().unwrap();
        assert!(
            store.pagerank_generation() > computed_before,
            "the first ranked read after refresh must recompute rather than serve the live old cache"
        );

        store.save_pagerank_cache(&pagerank_path).unwrap();
        let computed_after_incremental = store.pagerank_generation();
        assert!(pagerank_path.exists());
        fs::write(root.join("a.md"), "# A\n\ngamma body rewritten again\n").unwrap();
        let full = index_markdown_directory_with_store_and_deletion_count(
            &store,
            &root,
            &db_path,
            "default",
            "v",
            &[],
        )
        .unwrap();
        assert_eq!(
            full.publication.disposition,
            crate::manifest::GraphMutationPublicationDisposition::CommittedComplete
        );
        assert!(
            !pagerank_path.exists(),
            "full vault replacement must also retire the pre-mutation PageRank envelope"
        );
        let _ = store.pagerank_scores().unwrap();
        assert!(
            store.pagerank_generation() > computed_after_incremental,
            "ranked reads after full vault replacement must not reuse the live old cache"
        );
    }

    #[test]
    fn since_refresh_reuses_daemon_owned_store_without_second_writer() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\nalpha body\n"),
            ("removed.md", "# Removed\n\nold body\n"),
        ]);
        let db_path = root.join("brain.lbug");
        let store = GraphStore::open_or_create(&db_path).unwrap();
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();

        fs::write(root.join("a.md"), "# A\n\nbeta body\n").unwrap();
        fs::remove_file(root.join("removed.md")).unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::UNIX_EPOCH,
            &[],
        )
        .expect("daemon-owned refresh must not attempt a second GraphStore writer");

        assert_eq!(result.notes_updated, 1);
        assert_eq!(
            result.notes_deleted, 2,
            "one replacement plus one removed file"
        );
        assert_eq!(store.count_notes().unwrap(), 1);
        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].vault_uid,
            nestweaver_schema::vault_uid(
                "owned",
                // nw-138b: the directory-based indexer canonicalizes the vault root before
                // deriving the uid (index_md.rs:202/251). Tests must do the same, or on
                // macOS - where TMPDIR resolves through /private - they compute a
                // different uid than the code under test. The reader-based variant does
                // NOT canonicalize, so its tests must keep using the raw root.
                &std::fs::canonicalize(&root)
                    .unwrap_or_else(|_| root.clone())
                    .to_string_lossy(),
            )
        );
        assert_eq!(notes[0].title, "A");
    }

    #[test]
    fn since_refresh_atomically_replaces_a_tagged_incumbent() {
        let (_dir, root) = make_vault(&[("a.md", "# Old\n\n#keep old body\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();

        fs::write(root.join("a.md"), "# New\n\n#keep new body\n").unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        )
        .unwrap();

        assert_eq!(result.notes_updated, 1);
        assert_eq!(result.notes_deleted, 1);
        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "New");
        assert_eq!(store.list_tags(None).unwrap().len(), 1);
    }

    #[test]
    fn since_refresh_preserves_unchanged_inbound_wikilink_to_changed_note() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\n[[B#Target]]\n"),
            ("b.md", "# B\n\n## Target\n\nold body\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 1);

        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        fs::write(root.join("b.md"), "# B\n\n## Target\n\nchanged body\n").unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            since,
            &[],
        )
        .unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 1);
    }

    #[test]
    fn since_refresh_resolves_two_renamed_notes_independent_of_file_order() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# Old A\n\n[[Old B]]\n"),
            ("z.md", "# Old B\n\n[[Old A]]\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();

        fs::write(root.join("a.md"), "# New A\n\n[[New B]]\n").unwrap();
        fs::write(root.join("z.md"), "# New B\n\n[[New A]]\n").unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        )
        .unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 2);
    }

    #[test]
    fn since_refresh_garbage_collects_replaced_and_deleted_orphan_tags() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\n#old body\n"),
            ("b.md", "# B\n\n#sole body\n"),
        ]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        assert_eq!(store.list_tags(None).unwrap().len(), 2);

        fs::write(root.join("a.md"), "# A\n\n#new body\n").unwrap();
        fs::remove_file(root.join("b.md")).unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        )
        .unwrap();
        let tags = store.list_tags(None).unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "new");
    }

    #[test]
    fn since_refresh_uses_full_path_alias_and_confidence_resolution() {
        let (_dir, root) = make_vault(&[(
            "folder/source.md",
            "# Source\n\n[[plans/Rollout]]\n\n[[Short]]\n",
        )]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);

        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        fs::create_dir_all(root.join("folder/plans")).unwrap();
        fs::write(
            root.join("folder/plans/Rollout.md"),
            "---\nalias: Short\n---\n# Rollout\n",
        )
        .unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            since,
            &[],
        )
        .unwrap();
        assert_eq!(result.notes_updated, 1);
        assert_eq!(store.count_wikilink_edges().unwrap(), 2);
        let suspect = store.broken_wikilinks().unwrap();
        assert!(
            suspect
                .iter()
                .any(|link| (link.confidence - 0.7).abs() < 0.001)
        );
    }

    #[test]
    fn since_refresh_rederives_unresolved_frontmatter_typed_reference() {
        let (_dir, root) = make_vault(&[("a.md", "---\ndepends_on:\n  - Future\n---\n# A\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        assert!(store.typed_note_edges().unwrap().is_empty());

        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        fs::write(root.join("future.md"), "# Future\n").unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            since,
            &[],
        )
        .unwrap();
        assert_eq!(result.notes_updated, 1);
        let typed = store.typed_note_edges().unwrap();
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0].2, "DEPENDS_ON");
    }

    #[test]
    fn since_refresh_ignores_other_vaults_matching_unresolved_targets() {
        let (_a_dir, root_a) = make_vault(&[("a.md", "# A\n")]);
        let (_b_dir, root_b) = make_vault(&[("b.md", "# B\n\n[[Future]]\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root_a.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root_a, &db_path, "owned", "a", &[]).unwrap();
        index_markdown_directory_with_store(&store, &root_b, &db_path, "owned", "b", &[]).unwrap();
        let unresolved_before = store.all_unresolved_wikilinks().unwrap();
        assert_eq!(unresolved_before.len(), 1);

        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        fs::write(root_a.join("future.md"), "# Future\n").unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root_a,
            "owned",
            "a",
            since,
            &[],
        )
        .unwrap();

        assert_eq!(result.notes_updated, 1);
        assert_eq!(store.all_unresolved_wikilinks().unwrap(), unresolved_before);
    }

    #[test]
    fn since_refresh_preserves_project_membership_for_replacements_only() {
        // Two notes on purpose. With one, removing it also EMPTIES the vault,
        // which the nw-287 guard refuses — and the subject here is "a removed
        // file drops its project membership", not "a vault may be emptied by a
        // refresh". The second note keeps those two variables apart.
        let (_dir, root) = make_vault(&[("a.md", "# A\n\nold\n"), ("keep.md", "# Keep\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        let note_uid = store
            .list_notes(None)
            .unwrap()
            .iter()
            .find(|n| n.file_path.ends_with("a.md"))
            .map(|n| n.uid.clone())
            .unwrap();
        let project_uid = "proj:test:incremental-membership";
        store
            .insert_project(&nestweaver_schema::Project {
                uid: project_uid.to_string(),
                name: "Incremental membership".to_string(),
                summary: None,
                instance_id: "owned".to_string(),
            })
            .unwrap();
        store
            .batch_insert_project_note_edges(&[(project_uid, &note_uid)])
            .unwrap();

        fs::write(root.join("a.md"), "# A\n\nnew\n").unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        )
        .unwrap();
        assert_eq!(
            store.list_project_note_uids(project_uid).unwrap(),
            vec![note_uid.clone()]
        );

        // Full authoritative replacement has the same stable-UID preservation
        // contract; the refresh workflow may materialize projects later, but
        // it must not erase already-valid membership in the meantime.
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();
        assert_eq!(
            store.list_project_note_uids(project_uid).unwrap(),
            vec![note_uid.clone()]
        );

        fs::remove_file(root.join("a.md")).unwrap();
        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::UNIX_EPOCH,
            &[],
        )
        .unwrap();
        assert!(
            store
                .list_project_note_uids(project_uid)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn since_refresh_reads_only_changed_and_affected_sources() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingReader {
            inner: crate::content_reader::FilesystemReader,
            reads: AtomicUsize,
        }
        impl ContentReader for CountingReader {
            fn read_file(&self, rel_path: &Path) -> anyhow::Result<String> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.read_file(rel_path)
            }
            fn list_files(&self) -> anyhow::Result<Vec<PathBuf>> {
                self.inner.list_files()
            }
            fn file_meta_nanos(&self, rel_path: &Path) -> anyhow::Result<Option<(u64, u64)>> {
                self.inner.file_meta_nanos(rel_path)
            }
            fn root(&self) -> &Path {
                self.inner.root()
            }
            fn version_id(&self) -> &str {
                self.inner.version_id()
            }
        }

        let files = (0..101)
            .map(|index| {
                (
                    format!("note-{index}.md"),
                    format!("# Note {index}\n\nbody\n"),
                )
            })
            .collect::<Vec<_>>();
        let borrowed = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect::<Vec<_>>();
        let (_dir, root) = make_vault(&borrowed);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "old", &[]).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(1100));
        let since = std::time::SystemTime::now();
        fs::write(root.join("note-100.md"), "# Changed leaf\n\nnew body\n").unwrap();
        // The full index above canonicalized `root`; the reader must name the
        // same vault. Before nw-653 a non-canonical root here refreshed a
        // DIFFERENT (empty) vault identity and the mtime cutoff hid it.
        let reader = CountingReader {
            inner: crate::content_reader::FilesystemReader::new(&fs::canonicalize(&root).unwrap()),
            reads: AtomicUsize::new(0),
        };
        let ignore_set = crate::brainignore::load_brain_ignore(&root, &[]).unwrap();
        let result =
            index_markdown_since_with_reader(&store, &reader, "owned", "new", since, &ignore_set)
                .unwrap();
        assert_eq!(result.notes_updated, 1);
        assert_eq!(reader.reads.load(Ordering::SeqCst), 1);

        let generation = store.graph_generation();
        let result = index_markdown_since_with_reader(
            &store,
            &reader,
            "owned",
            "must-not-overwrite-noop",
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            &ignore_set,
        )
        .unwrap();
        assert_eq!(result.notes_updated, 0);
        assert_eq!(
            reader.reads.load(Ordering::SeqCst),
            1,
            "no-op reads no content"
        );
        assert_eq!(
            store.graph_generation(),
            generation,
            "no-op opens no mutation"
        );
        assert_eq!(
            store
                .lookup_vault(&vault_uid(
                    "owned",
                    &fs::canonicalize(&root).unwrap().to_string_lossy()
                ))
                .unwrap()
                .name,
            "new"
        );
    }

    #[test]
    fn since_refresh_creates_a_never_indexed_empty_vault_once() {
        let (_dir, root) = make_vault(&[]);
        let store = GraphStore::in_memory().unwrap();
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "empty",
            std::time::SystemTime::now(),
            &[],
        )
        .unwrap();
        assert_eq!(result.notes_updated, 0);
        let uid = vault_uid(
            "owned",
            // nw-138b: the directory-based indexer canonicalizes the vault root before
            // deriving the uid (index_md.rs:202/251). Tests must do the same, or on
            // macOS - where TMPDIR resolves through /private - they compute a
            // different uid than the code under test. The reader-based variant does
            // NOT canonicalize, so its tests must keep using the raw root.
            &std::fs::canonicalize(&root)
                .unwrap_or_else(|_| root.clone())
                .to_string_lossy(),
        );
        assert_eq!(store.lookup_vault(&uid).unwrap().name, "empty");
        let generation = store.graph_generation();

        index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "renamed-noop",
            std::time::SystemTime::now(),
            &[],
        )
        .unwrap();
        assert_eq!(store.lookup_vault(&uid).unwrap().name, "empty");
        assert_eq!(store.graph_generation(), generation);
    }

    /// nw-204, vault half. The vault side had NO synchronous tombstoning: a
    /// refresh that dropped notes left their vectors live and scored, and only
    /// a WRITABLE daemon's periodic reconciler repaired it — so a CLI-only
    /// `brain refresh`, or one against a read-only daemon, leaked forever.
    #[test]
    fn a_vault_refresh_tombstones_vectors_of_notes_it_drops() {
        let (_dir, root) = make_vault(&[("kept.md", "# Kept\n"), ("doomed.md", "# Doomed\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();

        let uid_of = |title: &str| {
            store
                .list_notes(None)
                .unwrap()
                .into_iter()
                .find(|note| note.title == title)
                .unwrap_or_else(|| panic!("{title} indexed"))
                .uid
        };
        let doomed_uid = uid_of("Doomed");
        let kept_uid = uid_of("Kept");

        store.set_embedding_metadata("test-model", 2).unwrap();
        // The doomed vector is the probe's nearest neighbour, so a regression
        // displaces the survivor rather than merely lingering unnoticed.
        assert!(store.add_embedding(&doomed_uid, vec![1.0, 0.0]));
        assert!(store.add_embedding(&kept_uid, vec![0.8, 0.6]));
        store.flush_embedding_index().unwrap();
        assert_eq!(
            store.try_vector_search(&[1.0, 0.0], 1).unwrap()[0].0,
            doomed_uid,
            "precondition: the doomed vector must outrank the survivor"
        );

        // Drop the note by ignoring it — the same delete path a removed file
        // takes, without racing the filesystem clock.
        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            &["doomed.md".to_string()],
        )
        .unwrap();
        assert_eq!(
            result.notes_deleted, 1,
            "precondition: the note was dropped"
        );

        let hits = store.try_vector_search(&[1.0, 0.0], 2).unwrap();
        assert!(
            !hits.iter().any(|(uid, _)| uid == &doomed_uid),
            "a dropped note's vector must not still be scored; got {hits:?}"
        );
        assert_eq!(
            hits.first().map(|(uid, _)| uid.as_str()),
            Some(kept_uid.as_str()),
            "the live note must take the top-k slot the dead vector held"
        );
        assert!(
            store.has_embedding(&kept_uid),
            "a surviving note must KEEP its vector"
        );
    }

    #[test]
    fn since_refresh_deletes_an_incumbent_that_becomes_ignored() {
        let (_dir, root) = make_vault(&[("kept.md", "# Kept\n"), ("ignored.md", "# Old\n")]);
        let store = GraphStore::in_memory().unwrap();
        let db_path = root.join("unused.lbug");
        index_markdown_directory_with_store(&store, &root, &db_path, "owned", "v", &[]).unwrap();

        let result = index_markdown_directory_since_with_store_and_ignore(
            &store,
            &root,
            "owned",
            "v",
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            &["ignored.md".to_string()],
        )
        .unwrap();
        assert_eq!(result.notes_updated, 0);
        assert_eq!(result.notes_deleted, 1);
        let notes = store.list_notes(None).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "Kept");
    }

    /// Build `n` distinct notes for a vault, with `make_note(0)` reusable so a
    /// caller can force a primary-key collision by pushing a duplicate.
    #[cfg(test)]
    fn atomic_test_note(v_uid: &str, i: usize) -> Note {
        use nestweaver_schema::NoteKind;
        Note {
            uid: format!("note:{v_uid}:{i}"),
            vault_uid: v_uid.to_string(),
            file_path: format!("n{i}.md"),
            title: format!("Note {i}"),
            note_kind: NoteKind::General,
            word_count: 3,
            content_hash: format!("hash{i}"),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        }
    }

    /// T2.2: the vault reindex must fold the cascade delete and the re-insert
    /// into ONE transaction, so a concurrent reader (a fresh connection, which
    /// is exactly what `count_notes` opens) can never observe the empty
    /// intermediate between the delete and the insert.
    ///
    /// This asserts the invariant deterministically via the transaction
    /// boundary: a reindex whose insert phase fails midway must leave the OLD
    /// vault fully intact — never 0 notes. With a separate-transaction delete
    /// (the pre-fix behaviour) the delete commits before the insert runs, so a
    /// failed insert leaves the vault empty (0 notes) → RED. With the delete
    /// and insert sharing one transaction, the failed insert rolls the delete
    /// back and the old vault survives → GREEN. The same single-transaction
    /// boundary is precisely what stops a concurrent reader from ever seeing 0
    /// during a normal (successful) reindex.
    #[test]
    fn vault_reindex_never_exposes_empty() {
        let store = GraphStore::in_memory().unwrap();
        let v_uid = "vlt:atomic";
        let vault = Vault {
            uid: v_uid.to_string(),
            name: "atomic".to_string(),
            root_path: "/tmp/atomic".to_string(),
            instance_id: "test-instance".to_string(),
        };

        // Initial index: N notes, vault did not previously exist.
        let n = 5usize;
        let notes: Vec<Note> = (0..n).map(|i| atomic_test_note(v_uid, i)).collect();
        let edges: Vec<(&str, &str)> = notes.iter().map(|nt| (v_uid, nt.uid.as_str())).collect();
        store
            .bulk_vault_reindex_write(
                &vault,
                false,
                &notes,
                &[],
                &[],
                &edges,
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
            .unwrap();
        assert_eq!(
            store.count_notes().unwrap(),
            n,
            "initial index should produce N notes"
        );

        // Reindex whose insert phase FAILS: two notes share a uid, so the second
        // CREATE violates the Note primary key — after the cascade delete has
        // already run inside the transaction.
        let mut bad_notes: Vec<Note> = (0..n).map(|i| atomic_test_note(v_uid, i)).collect();
        bad_notes.push(atomic_test_note(v_uid, 0)); // duplicate uid → PK violation
        let bad_edges: Vec<(&str, &str)> = bad_notes
            .iter()
            .map(|nt| (v_uid, nt.uid.as_str()))
            .collect();
        let result = store.bulk_vault_reindex_write(
            &vault,
            true,
            &bad_notes,
            &[],
            &[],
            &bad_edges,
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        );
        assert!(
            result.is_err(),
            "a duplicate note uid must fail the reindex write"
        );

        // The invariant: the failed reindex must NEVER have exposed an empty
        // vault. The old vault must survive the aborted transaction intact.
        assert_eq!(
            store.count_notes().unwrap(),
            n,
            "failed reindex exposed an EMPTY vault: the cascade delete committed \
             without the re-insert — delete and insert must share one transaction"
        );
    }

    /// T2.2: a background reader polling the note count throughout a series of
    /// full vault reindexes must never sample 0. This exercises the atomic
    /// delete+insert under real concurrency (a separate reader connection racing
    /// the writer's transaction), complementing the deterministic
    /// transaction-boundary assertion above.
    #[test]
    fn vault_reindex_concurrent_reader_never_sees_empty() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let store = Arc::new(GraphStore::in_memory().unwrap());
        let v_uid = "vlt:concurrent";
        let vault = Vault {
            uid: v_uid.to_string(),
            name: "concurrent".to_string(),
            root_path: "/tmp/concurrent".to_string(),
            instance_id: "test-instance".to_string(),
        };

        let n = 8usize;
        let seed: Vec<Note> = (0..n).map(|i| atomic_test_note(v_uid, i)).collect();
        let seed_edges: Vec<(&str, &str)> =
            seed.iter().map(|nt| (v_uid, nt.uid.as_str())).collect();
        store
            .bulk_vault_reindex_write(
                &vault,
                false,
                &seed,
                &[],
                &[],
                &seed_edges,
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
            .unwrap();

        // Reader thread: poll the note count until told to stop, recording the
        // minimum it ever observes.
        let stop = Arc::new(AtomicBool::new(false));
        let store_rd = Arc::clone(&store);
        let stop_rd = Arc::clone(&stop);
        let reader = std::thread::spawn(move || {
            let mut min_seen = usize::MAX;
            while !stop_rd.load(Ordering::Relaxed) {
                let c = store_rd.count_notes().unwrap();
                if c < min_seen {
                    min_seen = c;
                }
            }
            min_seen
        });

        // Writer: repeatedly reindex the whole vault (existing → cascade delete
        // + re-insert in one transaction).
        for _ in 0..40 {
            let notes: Vec<Note> = (0..n).map(|i| atomic_test_note(v_uid, i)).collect();
            let edges: Vec<(&str, &str)> =
                notes.iter().map(|nt| (v_uid, nt.uid.as_str())).collect();
            store
                .bulk_vault_reindex_write(
                    &vault,
                    true,
                    &notes,
                    &[],
                    &[],
                    &edges,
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
                .unwrap();
        }

        stop.store(true, Ordering::Relaxed);
        let min_seen = reader.join().unwrap();
        assert_ne!(
            min_seen, 0,
            "a concurrent reader observed an EMPTY vault mid-reindex; the cascade \
             delete and re-insert must be atomic"
        );
        assert_eq!(
            store.count_notes().unwrap(),
            n,
            "final vault state must have all N notes"
        );
    }
}
#[cfg(test)]
mod link_resolution_tests {
    use super::normalize_relative;

    /// nw-165: `..` and `.` segments must resolve against the source folder.
    #[test]
    fn relative_segments_normalize_against_the_source_folder() {
        assert_eq!(
            normalize_relative("workspaces/orbit/notes/2026-08/prd", "../research/x").as_deref(),
            Some("workspaces/orbit/notes/2026-08/research/x")
        );
        assert_eq!(
            normalize_relative("workspaces/orbit/backlog", "../../../backlog").as_deref(),
            Some("backlog")
        );
        assert_eq!(normalize_relative("a/b", "./c").as_deref(), Some("a/b/c"));
    }

    /// Escaping the vault root yields None rather than a path outside it.
    #[test]
    fn escaping_the_vault_root_is_refused() {
        assert_eq!(normalize_relative("a", "../../x"), None);
        assert_eq!(normalize_relative("", ".."), None);
    }
}

/// One shared CLI/daemon inventory: failed counts remain unavailable.
pub fn vault_inventory(store: &GraphStore, db_path: &Path) -> anyhow::Result<serde_json::Value> {
    vault_inventory_with_notes(store, db_path, |uid| store.list_notes(Some(uid)))
}

fn vault_inventory_with_notes(
    store: &GraphStore,
    db_path: &Path,
    list_notes: impl Fn(&str) -> Result<Vec<nestweaver_schema::Note>, nestweaver_store::StoreError>,
) -> anyhow::Result<serde_json::Value> {
    let vaults = store.list_vaults(None)?;
    let rows: Vec<_> = vaults
        .into_iter()
        .map(|v| {
            let recorded = crate::get_last_indexed_at(db_path, &v.uid);
            let (notes, last, source, error) = match list_notes(&v.uid) {
                Ok(notes) => {
                    let fallback = notes.iter().filter_map(|n| n.modified_at.clone()).max();
                    let source = if recorded.is_some() {
                        "extension_store"
                    } else if fallback.is_some() {
                        "file_mtime"
                    } else {
                        "none"
                    };
                    (Some(notes.len()), recorded.or(fallback), source, None)
                }
                Err(_) => {
                    let source = if recorded.is_some() {
                        "extension_store"
                    } else {
                        "unavailable"
                    };
                    (
                        None,
                        recorded,
                        source,
                        Some("note inventory unavailable; repair the store and retry"),
                    )
                }
            };
            serde_json::json!({"uid":v.uid,"name":v.name,"root_path":v.root_path,
            "instance_id":v.instance_id,"notes":notes,"last_indexed":last,
            "last_indexed_source":source,"inventory_error":error})
        })
        .collect();
    Ok(serde_json::json!(rows))
}

#[cfg(test)]
mod hardening_inventory_tests {
    use super::*;

    #[test]
    fn inventory_timestamp_source_distinguishes_recorded_fallback_and_unavailable() {
        let store = GraphStore::in_memory().unwrap();
        let vault = Vault {
            uid: "vlt:times".into(),
            name: "times".into(),
            root_path: "/fixture".into(),
            instance_id: "fixture".into(),
        };
        store.insert_vault(&vault).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.lbug");
        let note = nestweaver_schema::Note {
            uid: "note:times".into(),
            vault_uid: vault.uid.clone(),
            file_path: "n.md".into(),
            title: "N".into(),
            note_kind: nestweaver_schema::NoteKind::General,
            word_count: 1,
            content_hash: "h".into(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: Some("2000-01-01T00:00:00Z".into()),
            pagerank_score: None,
            embedding: None,
        };
        let fallback = vault_inventory_with_notes(&store, &db, |_| Ok(vec![note.clone()])).unwrap();
        assert_eq!(fallback[0]["last_indexed_source"], "file_mtime");
        assert_eq!(fallback[0]["last_indexed"], "2000-01-01T00:00:00Z");
        let empty = vault_inventory_with_notes(&store, &db, |_| Ok(vec![])).unwrap();
        assert_eq!(empty[0]["last_indexed_source"], "none");
        let failed = || Err(nestweaver_store::StoreError::Query("injected".into()));
        let unavailable = vault_inventory_with_notes(&store, &db, |_| failed()).unwrap();
        assert_eq!(unavailable[0]["last_indexed_source"], "unavailable");
        assert!(unavailable[0]["notes"].is_null());
        crate::record_last_indexed_at(&db, &vault.uid).unwrap();
        let recorded = vault_inventory_with_notes(&store, &db, |_| Ok(vec![note.clone()])).unwrap();
        assert_eq!(recorded[0]["last_indexed_source"], "extension_store");
        assert_ne!(recorded[0]["last_indexed"], fallback[0]["last_indexed"]);
        let failed_recorded = vault_inventory_with_notes(&store, &db, |_| failed()).unwrap();
        assert_eq!(failed_recorded[0]["last_indexed_source"], "extension_store");
        assert_eq!(
            failed_recorded[0]["last_indexed"],
            recorded[0]["last_indexed"]
        );
        assert!(failed_recorded[0]["notes"].is_null());
    }
    #[test]
    fn partial_inventory_keeps_failed_counts_null_and_real_empty_counts_zero() {
        let store = GraphStore::in_memory().unwrap();
        for uid in ["vlt:empty", "vlt:unreadable"] {
            store
                .insert_vault(&Vault {
                    uid: uid.into(),
                    name: uid.into(),
                    root_path: uid.into(),
                    instance_id: "fixture".into(),
                })
                .unwrap();
        }
        let value = vault_inventory_with_notes(&store, Path::new("unused.lbug"), |uid| {
            if uid == "vlt:unreadable" {
                Err(nestweaver_store::StoreError::Query(
                    "injected inventory read failure".into(),
                ))
            } else {
                store.list_notes(Some(uid))
            }
        })
        .unwrap();
        let rows = value.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let empty = rows.iter().find(|v| v["uid"] == "vlt:empty").unwrap();
        assert_eq!(empty["notes"], 0);
        assert_eq!(empty["instance_id"], "fixture");
        assert!(empty["inventory_error"].is_null());
        let failed = rows.iter().find(|v| v["uid"] == "vlt:unreadable").unwrap();
        assert!(failed["notes"].is_null());
        assert!(
            failed["inventory_error"]
                .as_str()
                .unwrap()
                .contains("unavailable")
        );
    }
}

#[cfg(test)]
mod vault_registration_refresh_tests {
    use super::*;

    /// nw-587 review: a no-change refresh returned before registering, so a
    /// vault indexed before registrations existed stayed unprotected until
    /// its content changed.
    #[test]
    fn a_no_change_refresh_registers_a_pre_existing_vault() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(vault.join("n.md"), "# N\n\nbody\n").unwrap();
        let db = dir.path().join("brain.lbug");
        index_markdown_directory(&vault, &db, "default", "vault").unwrap();
        // As if indexed by a binary that predates the registrations sidecar.
        std::fs::remove_file(crate::vault_registration::registrations_path(&db)).unwrap();

        let since = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let result =
            index_markdown_directory_since(&vault, &db, "default", "vault", since).unwrap();
        assert_eq!((result.notes_updated, result.notes_deleted), (0, 0));
        let registered = crate::vault_registration::registrations(&db).unwrap();
        assert_eq!(registered.len(), 1, "{registered:?}");
    }
}

#[cfg(test)]
mod watch_reconciliation_disclosure_tests {
    use super::*;

    /// nw-651 review: every vault watcher starts together and each one
    /// load-modify-writes this shared sidecar. Unserialised, one watcher's
    /// write replaced another's, and a reader catching a half-written file
    /// parsed it as empty and wrote that back — dropping every vault's owed
    /// reconciliation. Concurrent writers must all land.
    #[test]
    fn concurrent_debt_records_for_different_vaults_all_land() {
        const VAULTS: usize = 16;
        for round in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("brain.lbug");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(VAULTS));
            let handles: Vec<_> = (0..VAULTS)
                .map(|i| {
                    let (db_path, barrier) = (db_path.clone(), barrier.clone());
                    let root = dir.path().join(format!("vault-{i}"));
                    std::thread::spawn(move || {
                        barrier.wait();
                        record_vault_reconciliation_debt(
                            Some(&db_path),
                            &root,
                            &[root.join("n.md")],
                            Some("injected"),
                        );
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
            let owed = load_skipped_notes_sidecar(&db_path).reconciliation_pending;
            assert_eq!(owed.len(), VAULTS, "round {round}: {:?}", owed.keys());
        }
    }

    /// nw-653 review: the sidecar is shared by every vault in the database,
    /// so one vault's successful reconciliation must not clear another's
    /// debt, even for the same relative path or the whole-vault "." entry.
    #[test]
    fn one_vaults_reconciliation_leaves_another_vaults_debt_intact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        for root in [&first, &second] {
            record_vault_reconciliation_debt(
                Some(&db_path),
                root,
                &[root.join("same.md")],
                Some("injected"),
            );
        }
        // An uncomputable drift for the second vault (disclosed for the root).
        record_vault_reconciliation_debt(
            Some(&db_path),
            &second,
            std::slice::from_ref(&second),
            Some("injected"),
        );
        record_vault_reconciliation_debt(Some(&db_path), &first, &[], None);

        let (skipped, _) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(
            skipped["reconciliation_pending"],
            serde_json::json!(1),
            "{skipped}"
        );
        let owed = skipped["reconciliation_pending_notes"][0]["path"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            Path::new(&owed).starts_with(&second),
            "the second vault's debt must survive: {skipped}"
        );
    }

    /// nw-653 review: the skipped list is capped at 50 and was sorted by
    /// path, so an owed reconciliation could be cut by brainignored entries
    /// that sort ahead of it (the live brain already has 33), and status
    /// showed bare paths, so an owed note read like an ignored one.
    #[test]
    fn owed_reconciliation_survives_the_skipped_list_cap_with_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let vault_root = dir.path().join("vault");
        let ignored: Vec<SkippedFile> = (0..60)
            .map(|index| {
                SkippedFile::new(
                    format!("a-ignored-{index:02}.md"),
                    SkipReasonCode::Ignored,
                    "matched .brainignore pattern",
                )
            })
            .collect();
        persist_skipped_notes_replace(Some(&db_path), &vault_root, &ignored, &[], &[]);
        record_vault_reconciliation_debt(
            Some(&db_path),
            &vault_root,
            &[vault_root.join("z-owed.md")],
            Some("injected"),
        );

        let (skipped, _) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(
            skipped["reconciliation_pending"],
            serde_json::json!(1),
            "{skipped}"
        );
        // nw-p8p1: the owed note is listed once, with its reason, under
        // `reconciliation_pending_notes` -- not again as a skipped path.
        assert!(
            !skipped["paths"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(
                    vault_root.join("z-owed.md").to_string_lossy()
                )),
            "{skipped}"
        );
        let owed = &skipped["reconciliation_pending_notes"][0];
        assert_eq!(
            owed["path"],
            serde_json::json!(vault_root.join("z-owed.md").to_string_lossy()),
            "{skipped}"
        );
        assert!(
            owed["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with(WATCH_RECONCILIATION_PENDING_REASON)),
            "{skipped}"
        );

        // A later full index (replace) must not silently drop the debt the
        // watcher still owes; clearing it is the watcher's success path.
        persist_skipped_notes_replace(Some(&db_path), &vault_root, &ignored, &[], &[]);
        let (skipped, _) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(
            skipped["reconciliation_pending"],
            serde_json::json!(1),
            "{skipped}"
        );

        record_vault_reconciliation_debt(
            Some(&db_path),
            &vault_root,
            &[vault_root.join("z-owed.md")],
            None,
        );
        let (skipped, _) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(
            skipped["reconciliation_pending"],
            serde_json::json!(0),
            "{skipped}"
        );
        assert_ne!(
            skipped["paths"][0],
            serde_json::json!(vault_root.join("z-owed.md").to_string_lossy()),
            "{skipped}"
        );
    }

    #[test]
    fn vault_reconciliation_settlement_preserves_root_and_descendant_debt() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let root = dir.path().join("vault");
        let landed = root.join("former-note.md");
        let nested = landed.join("still-owed.md");
        record_vault_reconciliation_debt(
            Some(&db_path),
            &root,
            &[root.clone(), landed.clone(), nested.clone()],
            Some("earlier collision"),
        );

        clear_vault_reconciliation_paths(&db_path, &root, &[root.clone(), landed]);

        let sidecar = load_skipped_notes_sidecar(&db_path);
        let rows = &sidecar.reconciliation_pending[root.to_string_lossy().as_ref()];
        let owed: Vec<_> = rows.iter().map(|row| Path::new(&row.path)).collect();
        assert_eq!(owed, vec![root.as_path(), nested.as_path()]);
        assert!(
            rows.iter()
                .all(|row| row.reason.contains("earlier collision"))
        );
    }

    /// nw-p8p1: status listed skipped rows as bare paths (no vault, no
    /// reason, so not the remedy the row carries), and an owed note twice:
    /// once mirrored into the skipped list, once under pending.
    #[test]
    fn skipped_notes_status_json_lists_rows_with_reasons_and_omits_owed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let vault_root = dir.path().join("vault");
        let locked = crate::index::disclose_pruned_dir(
            crate::content_reader::SkippedDir {
                path: "locked".to_string(),
                reason: crate::content_reader::UNSEARCHABLE_WATCHED_DIR_REASON.to_string(),
                matched_pattern: None,
                detail: Some("Permission denied (os error 13)".to_string()),
            },
            crate::index::SkipDirCaller::Vault,
        )
        .expect("a watched-refresh row is disclosed");
        persist_skipped_notes_replace(Some(&db_path), &vault_root, &[locked], &[], &[]);
        let owed = vault_root.join("locked/Locked Note.md");
        record_vault_owed_paths(
            Some(&db_path),
            &vault_root,
            std::slice::from_ref(&owed),
            "a watched note could not be read",
            false,
            OWED_UNREADABLE_NOTE,
        );
        assert_eq!(
            load_skipped_notes_sidecar(&db_path).merged_skipped().len(),
            2,
            "precondition: the owed note is mirrored into the skipped rows"
        );

        let (skipped, _) = skipped_notes_status_json(Some(&db_path));
        assert_eq!(skipped["count"], serde_json::json!(1), "{skipped}");
        assert_eq!(skipped["paths"], serde_json::json!(["locked"]), "{skipped}");
        let rows = skipped["rows"].as_array().expect("rows with reasons");
        assert_eq!(rows.len(), 1, "{skipped}");
        assert_eq!(
            rows[0]["vault_root"],
            serde_json::json!(vault_root.to_string_lossy())
        );
        assert_eq!(rows[0]["path"], serde_json::json!("locked"));
        assert_eq!(rows[0]["reason_code"], serde_json::json!("read_error"));
        assert!(
            rows[0]["reason"].as_str().is_some_and(
                |reason| reason.starts_with("directory `locked` could not be searched")
            ),
            "{skipped}"
        );
        assert_eq!(skipped["reconciliation_pending"], serde_json::json!(1));
        assert_eq!(
            skipped["reconciliation_pending_notes"][0]["path"],
            serde_json::json!(owed.to_string_lossy()),
            "{skipped}"
        );
    }

    /// nw-664 review: a vault and a repo at the SAME root keep separate debt
    /// and memory. Unprefixed keys let the code watcher's success clear the
    /// vault's owed notes, and a repo removal wipe the vault's mtimes. Code
    /// debt is also never mirrored into the skipped-NOTES list.
    #[test]
    fn code_and_vault_watch_state_at_one_root_do_not_clobber_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let root = dir.path().join("shared");
        let note = root.join("Owed.md");
        record_vault_reconciliation_debt(
            Some(&db_path),
            &root,
            std::slice::from_ref(&note),
            Some("boom"),
        );
        update_skipped_notes_sidecar(&db_path, |mut sidecar| {
            sidecar.unindexable_mtimes.insert(
                root.join("Broken.md").to_string_lossy().into_owned(),
                "t".into(),
            );
            Some(sidecar)
        });
        record_code_reconciliation_debt(
            &db_path,
            &root,
            vec![SkippedFile::new(
                root.join("src/a.js").to_string_lossy().into_owned(),
                SkipReasonCode::Other,
                format!("{WATCH_RECONCILIATION_PENDING_REASON}: code"),
            )],
        );
        record_code_unindexable_stamps(&db_path, &[], &[(root.join("src/x.js"), "1:2".into())]);
        let sidecar = load_skipped_notes_sidecar(&db_path);
        assert_eq!(sidecar.reconciliation_pending.len(), 2, "{sidecar:?}");
        assert_eq!(
            sidecar
                .merged_skipped()
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>(),
            vec![note.to_string_lossy().into_owned()],
            "only vault debt is mirrored as a skipped note"
        );

        record_code_reconciliation_debt(&db_path, &root, Vec::new());
        forget_repo_watch_state(&db_path, &root);
        let sidecar = load_skipped_notes_sidecar(&db_path);
        assert_eq!(
            sidecar.reconciliation_pending.keys().collect::<Vec<_>>(),
            vec![&root.to_string_lossy().into_owned()],
            "the vault's debt survives the code watcher's clear and the repo's removal"
        );
        assert_eq!(
            sidecar.unindexable_mtimes.keys().collect::<Vec<_>>(),
            vec![&root.join("Broken.md").to_string_lossy().into_owned()],
            "the vault's memory survives; the repo's is forgotten"
        );
    }
}

#[cfg(test)]
mod duplicate_vault_name_tests {
    use super::*;

    fn vault_at(parent: &Path, body: &str) -> PathBuf {
        let root = parent.join("vault");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Orphan.md"), format!("# Orphan\n\n{body}\n")).unwrap();
        std::fs::canonicalize(root).unwrap()
    }

    /// nw-608: a copied database kept `r4-vault` at its original root, and
    /// registering the same name at a NEW root forked it into two same-named
    /// vaults — `brain search` returned both notes and `brain remove r4-vault`
    /// became ambiguous. Both vault-publication routes (full and `--since`)
    /// must refuse, name the existing root, and say how to move or remove it.
    #[test]
    fn a_second_root_under_an_existing_vault_name_is_refused_on_both_routes() {
        let original_dir = tempfile::tempdir().unwrap();
        let copy_dir = tempfile::tempdir().unwrap();
        let original = vault_at(original_dir.path(), "original");
        let copy = vault_at(copy_dir.path(), "copy");
        let db = original_dir.path().join("brain.lbug");
        index_markdown_directory(&original, &db, "default", "r4-vault").unwrap();

        let full = index_markdown_directory(&copy, &db, "default", "r4-vault")
            .err()
            .expect("the full route must refuse a second root under the name");
        let since = index_markdown_directory_since(
            &copy,
            &db,
            "default",
            "r4-vault",
            std::time::UNIX_EPOCH,
        )
        .err()
        .expect("the --since route must refuse a second root under the name");
        for err in [full, since] {
            let message = format!("{err:#}");
            assert!(
                message.contains("r4-vault")
                    && message.contains(&*original.to_string_lossy())
                    && message.contains("brain remove"),
                "{message}"
            );
        }
        let store = GraphStore::open_or_create(&db).unwrap();
        let vaults = store.list_vaults(None).unwrap();
        assert_eq!(vaults.len(), 1, "{vaults:?}");
        drop(store);

        // Counterweight: the SAME root under the same name still refreshes,
        // and a unique name at the new root still indexes.
        index_markdown_directory(&original, &db, "default", "r4-vault").unwrap();
        index_markdown_directory_since(
            &original,
            &db,
            "default",
            "r4-vault",
            std::time::UNIX_EPOCH,
        )
        .unwrap();
        let unique = index_markdown_directory(&copy, &db, "default", "r4-copy").unwrap();
        assert_eq!(unique.notes_count, 1);
    }

    /// No name (an empty one) is not a rename. Both roots here are named
    /// `vault`, so defaulting a refresh of the `other`-named copy to its
    /// directory name collided with the original and the refresh was refused.
    /// Without a name a registered vault keeps its own; a new one takes its
    /// directory's.
    #[test]
    fn a_refresh_without_a_name_keeps_the_registered_name_on_both_routes() {
        let original_dir = tempfile::tempdir().unwrap();
        let copy_dir = tempfile::tempdir().unwrap();
        let original = vault_at(original_dir.path(), "original");
        let copy = vault_at(copy_dir.path(), "copy");
        let db = original_dir.path().join("brain.lbug");
        let first = index_markdown_directory(&original, &db, "default", "").unwrap();
        assert_eq!(
            first.vault_name, "vault",
            "a new vault takes its directory's name"
        );
        index_markdown_directory(&copy, &db, "default", "other").unwrap();

        let full = index_markdown_directory(&copy, &db, "default", "").unwrap();
        assert_eq!(full.vault_name, "other");
        index_markdown_directory_since(&copy, &db, "default", "", std::time::UNIX_EPOCH).unwrap();
        let store = GraphStore::open_or_create(&db).unwrap();
        let mut names: Vec<String> = store
            .list_vaults(None)
            .unwrap()
            .into_iter()
            .map(|vault| vault.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["other".to_string(), "vault".to_string()]);
        drop(store);

        // Counterweight: an EXPLICIT name equal to the directory's is still a
        // rename onto the original's name, and is refused.
        let error = index_markdown_directory(&copy, &db, "default", "vault")
            .err()
            .expect("an explicit rename onto another root's name is refused");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<crate::vault_registration::DuplicateVaultName>()),
            "{error:#}"
        );
    }

    #[test]
    fn interrupted_first_vault_index_reports_add_and_clears_after_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = vault_at(&dir.path().join("my vault"), "fixture");
        let db = dir.path().join("test.lbug");
        {
            let store = GraphStore::open_or_create(&db).unwrap();
            record_vault_index_interrupted(Some(&db), &root);
            let (status, _) = skipped_notes_status_json_for_store(&store, Some(&db));
            let row = &status["reconciliation_pending_notes"][0];
            let command = row["recovery_command"].as_str().unwrap();
            assert!(command.starts_with("nestweaver brain add '"), "{command}");
            assert!(command.contains("my vault/vault'"), "{command}");
        }
        index_markdown_directory(&root, &db, "default", "v").unwrap();
        assert_eq!(
            skipped_notes_status_json(Some(&db)).0["reconciliation_pending"],
            0
        );
    }

    /// QA: a full vault index killed after its scan (before its one graph
    /// transaction committed) left the graph at its old state while search,
    /// rebuilt from the bodies on disk, showed the new text, and `brain
    /// status` read current. The row recorded before the write survives that
    /// death and is disclosed until a full index of the vault lands.
    #[test]
    fn an_interrupted_full_vault_index_is_disclosed_until_one_lands() {
        let vault_dir = tempfile::tempdir().unwrap();
        let root = vault_at(vault_dir.path(), "body");
        let db_dir = tempfile::tempdir().unwrap();
        let db = db_dir.path().join("brain.lbug");
        index_markdown_directory(&root, &db, "default", "v").unwrap();
        let pending = || skipped_notes_status_json(Some(&db)).0["reconciliation_pending"].clone();
        assert_eq!(pending(), 0, "a finished index owes nothing");

        // What a process killed between the scan and the commit leaves.
        record_vault_index_interrupted(Some(&db), &root);
        assert_eq!(pending(), 1);
        {
            let store = GraphStore::open_or_create(&db).unwrap();
            let notes = skipped_notes_status_json_for_store(&store, Some(&db)).0["reconciliation_pending_notes"].clone();
            assert!(
                notes.to_string().contains("brain refresh"),
                "the disclosure names the remedy: {notes}"
            );
        }

        index_markdown_directory(&root, &db, "default", "v").unwrap();
        assert_eq!(pending(), 0, "a full index that lands retires the row");
    }
}
