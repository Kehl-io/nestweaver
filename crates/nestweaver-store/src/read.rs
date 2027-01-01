use std::collections::{HashMap, HashSet};

use lbug::Value;
use nestweaver_schema::{
    Contract, EntryPointKind, Heading, Note, NoteKind, Project, Repo, Section, Service, Symbol,
    SymbolKind, Tag, Vault, Visibility,
};
use serde::Serialize;

use crate::db::GraphStore;
use crate::error::StoreError;

/// A lightweight symbol representation used for clustering.
#[derive(Debug, Clone, Serialize)]
pub struct SymbolBasic {
    pub uid: String,
    pub name: String,
    pub file_path: String,
    pub kind: String,
    /// Needed because `file_path` is REPO-RELATIVE. Any per-file lookup keyed
    /// on the path alone matches the wrong repo whenever two repos share a
    /// name — `src/main.rs`, `README.md` (nw-233). Parsing it back out of `uid`
    /// is not an option: `repo_uid` itself contains colons.
    pub repo_uid: String,
}

/// Edge data for clustering: (source_uid, target_uid, confidence).
pub type CodeEdge = (String, String, f64);

/// Edge data with type and evidence: (source_uid, target_uid, edge_type, confidence, evidence_json).
pub type TypedEdge = (String, String, String, f64, String);

/// Bounded forward adjacency: (callees with edge types, redacted count, work cut).
pub type BoundedFlowCallees = (Vec<(Symbol, String)>, usize, bool);

/// Bounded tag membership: (note tag sets, work cut).
pub type BoundedNoteTagSets = (Vec<(String, Vec<String>)>, bool);

/// One vault relation, described exactly once.
///
/// nw-288 was two independent enumerations of "the vault's edges" in one
/// codebase — [`crate::GraphScope::notes_only`] ranked the subgraph over nine
/// relations while `export` ranked it over zero — and only one of them was
/// complete. Both now read this list, so a vault relation added to ranking
/// cannot be missed by export a second time.
#[derive(Debug, Clone, Copy)]
pub struct VaultRelation {
    /// The relationship table name as it appears in the graph.
    pub rel: &'static str,
    pub from: &'static str,
    pub to: &'static str,
    /// Whether the relation carries a `confidence` property to select.
    pub scored: bool,
    /// Whether the relation belongs to [`crate::GraphScope::notes_only`].
    ///
    /// `VAULT_HAS_NOTE` does not: that scope declares Note/Heading/Section/Tag
    /// nodes and no Vault node, so including the edge would point PPR at a
    /// node it never enumerated. Export DOES declare Vault nodes, which is
    /// why the inventory carries the relation and the scope filters it out
    /// rather than the inventory omitting it.
    pub in_notes_scope: bool,
}

/// Every relation wholly inside the vault domain.
pub const VAULT_RELATIONS: &[VaultRelation] = &[
    VaultRelation {
        rel: "VAULT_HAS_NOTE",
        from: "Vault",
        to: "Note",
        scored: false,
        in_notes_scope: false,
    },
    VaultRelation {
        rel: "NOTE_HAS_HEADING",
        from: "Note",
        to: "Heading",
        scored: false,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "NOTE_HAS_SECTION",
        from: "Note",
        to: "Section",
        scored: false,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "HEADING_HAS_SECTION",
        from: "Heading",
        to: "Section",
        scored: false,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "HEADING_PARENT",
        from: "Heading",
        to: "Heading",
        scored: false,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "WIKILINK_TO_NOTE",
        from: "Section",
        to: "Note",
        scored: true,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "WIKILINK_TO_HEADING",
        from: "Section",
        to: "Heading",
        scored: true,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "NOTE_TAGGED_WITH",
        from: "Note",
        to: "Tag",
        scored: false,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "SECTION_TAGGED_WITH",
        from: "Section",
        to: "Tag",
        scored: false,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "SUPERSEDES",
        from: "Note",
        to: "Note",
        scored: true,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "DEPENDS_ON",
        from: "Note",
        to: "Note",
        scored: true,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "CAUSED_BY",
        from: "Note",
        to: "Note",
        scored: true,
        in_notes_scope: true,
    },
    VaultRelation {
        rel: "RELATES_TO",
        from: "Note",
        to: "Note",
        scored: true,
        in_notes_scope: true,
    },
];

/// The cross-domain bridges. Without these a "code + vault" export is two
/// disconnected components rather than the unified graph the product claims.
pub const VAULT_CODE_BRIDGE_RELATIONS: &[VaultRelation] = &[
    VaultRelation {
        rel: "REFERENCES_CODE_NOTE_TO_SYMBOL",
        from: "Note",
        to: "Symbol",
        scored: true,
        in_notes_scope: false,
    },
    VaultRelation {
        rel: "REFERENCES_CODE_SECTION_TO_SYMBOL",
        from: "Section",
        to: "Symbol",
        scored: true,
        in_notes_scope: false,
    },
];

/// Combined symbols and edges for clustering algorithms.
pub type CodeGraph = (Vec<SymbolBasic>, Vec<CodeEdge>);

/// Caller and callee names keyed by symbol UID for batched summary rendering.
pub type SummaryAdjacency = HashMap<String, (Vec<String>, Vec<String>)>;

/// A single inbound wikilink to a target Note — the source side of the edge.
#[derive(Debug, Clone, Serialize)]
pub struct BacklinkRow {
    pub source_note_uid: String,
    pub source_note_title: String,
    pub source_note_path: String,
    pub source_section_uid: String,
    pub confidence: f32,
    pub display: Option<String>,
}

/// A wikilink edge whose resolution is suspect (confidence below 1.0).
/// Surfaced by `brain_broken_links` so the source note + link text are known
/// without a follow-up read.
#[derive(Debug, Clone, Serialize)]
pub struct BrokenWikilinkRow {
    pub source_uid: String,
    pub source_path: String,
    pub source_title: String,
    pub wikilink_text: String,
    pub confidence: f32,
    /// The note UID this edge currently points at (the low-confidence target).
    pub current_target_uid: String,
    /// How many distinct notes this link resolved to: 0 when unresolved, 1
    /// for a single (lower-confidence) target, more than 1 when ambiguous.
    pub candidate_count: usize,
}

/// A lightweight note row used by orphan detection and topic clustering.
/// Only the fields those queries need — no body load.
#[derive(Debug, Clone, Serialize)]
pub struct NoteLite {
    pub uid: String,
    pub title: String,
    pub file_path: String,
    pub vault_uid: String,
    pub pagerank_score: f64,
}

/// A cross-repo reference between two symbols.
#[derive(Debug, Clone, Serialize)]
pub struct CrossRepoRef {
    pub source_uid: String,
    pub source_name: String,
    /// Populated only when the query returns repo context (e.g. `list_all_cross_repo_links`).
    pub source_repo_uid: Option<String>,
    pub target_uid: String,
    pub target_name: String,
    /// Populated only when the query returns repo context (e.g. `list_all_cross_repo_links`).
    pub target_repo_uid: Option<String>,
    pub link_type: String,
    pub confidence: f32,
}

/// Extract a String value from a row column, returning an error on type mismatch or out-of-bounds.
/// Corruption canary for a returned string. An embedded NUL byte is never
/// valid in any column NestWeaver stores (symbol names, uids, paths, note
/// bodies, signatures — none contain NUL), and both corruption patterns
/// observed from the storage engine's partial string scans (LadybugDB #678)
/// contained NUL: fully-zeroed values and garbage-prefixed ones alike. It is a
/// one-byte scan with zero false-positive risk. Broader control-character
/// checks are deliberately left to field-aware callers (a note body may hold a
/// form feed); NUL is the universal, safe-to-fail-on signal (Google SRE Ch. 26
/// on validating only invariants that cause user-facing devastation).
pub(crate) fn string_is_corrupt(s: &str) -> bool {
    s.as_bytes().contains(&0)
}

/// nw-670 re-review N3: a query against a REL table this database does not
/// have yet (created by a newer schema; read-only opens do not run schema
/// init) reads as "no rows" rather than failing the caller. Any other error
/// passes through.
pub(crate) fn tolerate_missing_table<T: Default>(
    result: Result<T, StoreError>,
) -> Result<T, StoreError> {
    match result {
        Err(StoreError::Query(message)) if message.contains("does not exist") => {
            tracing::trace!("query skipped, table not in this database yet: {message}");
            Ok(T::default())
        }
        other => other,
    }
}

/// Compatibility for one absent project membership relation, never for a
/// missing node table, property, function or failed hydration. The pinned
/// database binder identifies the absent table explicitly in this diagnostic.
fn tolerate_missing_project_relation<T: Default>(
    result: Result<T, StoreError>,
    relation: &str,
) -> Result<T, StoreError> {
    match result {
        Err(StoreError::Query(message))
            if message.contains(&format!("Table {relation} does not exist.")) =>
        {
            tracing::trace!(
                relation,
                "project membership relation is not in this database yet"
            );
            Ok(T::default())
        }
        other => other,
    }
}

/// Only the pinned binder's diagnostic for the selected relationship is
/// schema compatibility evidence. Missing properties, native interruption and
/// other failures must not masquerade as a successful empty relation.
pub(crate) fn is_missing_relationship(error: &lbug::Error, relation: &str) -> bool {
    matches!(error, lbug::Error::FailedQuery(message) | lbug::Error::FailedPreparedStatement(message)
        if message == &format!("Binder exception: Table {relation} does not exist."))
}

pub(crate) fn classify_relationship_read_failure(error: lbug::Error) -> StoreError {
    if let Err(cancelled) = GraphStore::check_read_deadline() {
        return cancelled;
    }
    StoreError::from(error)
}

pub(crate) fn extract_string(row: &[Value], idx: usize) -> Result<String, StoreError> {
    let val = row
        .get(idx)
        .ok_or_else(|| StoreError::Query(format!("column {idx} out of bounds")))?;
    match val {
        Value::String(s) if string_is_corrupt(s) => Err(StoreError::CorruptValue {
            column: idx,
            reason: "embedded NUL byte (storage-engine partial-scan corruption)".to_string(),
        }),
        Value::String(s) => Ok(s.clone()),
        Value::Null(_) => Ok(String::new()),
        other => Err(StoreError::Query(format!(
            "expected String at column {idx}, got {other:?}"
        ))),
    }
}

/// A source display name, read tolerantly. A name holding a control
/// character could be stored before names were validated, and one with a NUL
/// made every vault listing fail the canary in [`extract_string`] — including
/// the listing `brain remove` needs to find the vault to delete. The name is
/// display-only (uid and root path identify the source), so it is returned
/// with control characters escaped instead of failing the whole listing.
pub(crate) fn extract_source_display_name(row: &[Value], idx: usize) -> Result<String, StoreError> {
    match row.get(idx) {
        Some(Value::String(s)) if s.chars().any(char::is_control) => {
            let escaped: String = s
                .chars()
                .map(|c| {
                    if c.is_control() {
                        c.escape_unicode().to_string()
                    } else {
                        c.to_string()
                    }
                })
                .collect();
            tracing::warn!(
                name = %escaped,
                "stored source name contains control characters; returning it escaped"
            );
            Ok(escaped)
        }
        _ => extract_string(row, idx),
    }
}

/// One keyset page of notes from [`GraphStore::list_notes_after`].
#[derive(Debug, Clone, Default)]
pub struct NoteKeysetPage {
    /// Decoded notes, uid-ordered. May be shorter than the requested limit
    /// even mid-vault: corrupt rows are dropped (and disclosed via tracing).
    pub notes: Vec<Note>,
    /// Cursor for the next page — the uid of the last row the scan reached,
    /// decoded or not. `None` only when the scan returned fewer rows than the
    /// limit, i.e. there is nothing after this page.
    pub next_after: Option<String>,
}

/// What a whole-corpus scan actually covered.
///
/// nw-335 made the whole-corpus scans TOLERATE a corrupt row instead of losing
/// the corpus to it, and disclosed the skip with a `tracing::warn!`. A log line
/// is legible to a human tailing logs and invisible to the caller — so a caller
/// that makes a COMPLETENESS claim ("N of M symbols unreachable") or a SAFETY
/// claim ("these are the tests you need to run") could state it over a
/// knowingly-incomplete corpus and still read as usable. That is nw-324
/// verbatim: `affected-tests` selecting zero tests and reporting
/// `selection-usable` while a green build shipped a regression.
///
/// So the skip is a RETURN VALUE, not just a log. Callers that claim
/// completeness or safety take the `*_with_integrity` sibling of their scan and
/// degrade on [`ScanIntegrity::is_degraded`]; callers that claim nothing keep
/// the plain scan. Modelled on `blast_radius::Coverage`, which exists for the
/// same reason on the traversal side: it lets a consumer tell "no impact" from
/// "incomplete coverage".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ScanIntegrity {
    /// Rows decoded and returned to the caller.
    pub returned: usize,
    /// Rows the scan reached but could not decode, and therefore DROPPED. Any
    /// total computed over `returned` is a floor while this is non-zero.
    pub skipped_corrupt: usize,
    /// The first corruption encountered, for disclosure to an operator.
    pub first_reason: Option<String>,
}

impl ScanIntegrity {
    /// The scan saw the whole corpus: every row it reached, it returned.
    pub fn is_complete(&self) -> bool {
        self.skipped_corrupt == 0
    }

    /// Rows were dropped — any count over this scan is a floor, and any
    /// safety decision taken on it is taken on a partial graph.
    pub fn is_degraded(&self) -> bool {
        self.skipped_corrupt > 0
    }

    /// A one-line disclosure for a caller that has to tell a user why its
    /// numbers are a floor. `None` when the scan was complete, so that
    /// `if let Some(..)` is the whole disclosure path.
    pub fn disclosure(&self) -> Option<String> {
        if self.is_complete() {
            return None;
        }
        Some(format!(
            "coverage DEGRADED: {} corrupt row(s) skipped, {} kept; first: {}. \
             Counts are a floor. Repair by re-writing the affected source: \
             `nestweaver index --repo <path> --force` for code, `nestweaver brain refresh \
             <vault>` for notes, or restore a backup with `nestweaver backup restore <archive> \
             --data-dir <dir>`.",
            self.skipped_corrupt,
            self.returned,
            self.first_reason.as_deref().unwrap_or("unknown")
        ))
    }
}

/// Collect a whole-corpus scan, degrading on a corrupt row rather than losing
/// the corpus to it.
///
/// nw-335: `extract_string`'s NUL canary is a LadybugDB #678 detector, and
/// `rows.map(row_to_x).collect::<Result<Vec<_>, _>>()` short-circuits on the
/// first `Err` -- so ONE unreadable row emptied the entire vector. Both global
/// derived indexes are built by consuming exactly these vectors (Tantivy's
/// `write_full_corpus_with_fields` reads notes + headings + sections; the regex
/// trigram corpus reads notes + sections + symbols), so a single note holding a
/// pasted NUL took search to `docs=0` brain-wide while `brain status` still
/// reported a healthy graph. A row the reader will not return is ONE lost row.
///
/// Only `CorruptValue` degrades. A type mismatch or an out-of-bounds column is a
/// real query defect and still aborts: this is a corruption-tolerance seam, not
/// a blanket `ok()`.
///
/// The precedent is `traverse.rs`, which skips a garbled caller uid and keeps
/// walking. What that site got right and `extract_string` got wrong is that the
/// canary fires on a NAVIGATIONAL key, where a NUL genuinely cannot be
/// legitimate; `text_content` and `title` are CONTENT, where it merely should
/// not be -- and is now stripped at ingest so that it is not.
/// Returns the rows AND a [`ScanIntegrity`]. The integrity value is the point:
/// the `tracing::warn!` below discloses the skip to an operator, and only the
/// return value discloses it to the caller.
pub(crate) fn collect_tolerating_corrupt<T>(
    rows: impl Iterator<Item = Result<T, StoreError>>,
    what: &str,
) -> Result<(Vec<T>, ScanIntegrity), StoreError> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut first_reason: Option<String> = None;
    for row in rows {
        GraphStore::check_read_deadline()?;
        match row {
            Ok(value) => out.push(value),
            Err(StoreError::CorruptValue { column, reason }) => {
                skipped += 1;
                if first_reason.is_none() {
                    first_reason = Some(format!("column {column}: {reason}"));
                }
            }
            Err(other) => return Err(other),
        }
    }
    let integrity = ScanIntegrity {
        returned: out.len(),
        skipped_corrupt: skipped,
        first_reason,
    };
    if let Some(disclosure) = integrity.disclosure() {
        // Disclose, do not swallow: the caller's coverage is DEGRADED and an
        // operator reading "search found nothing" needs to know why. The
        // caller learns the same fact from `integrity`.
        tracing::warn!("{what}: {disclosure}");
    }
    Ok((out, integrity))
}

fn extract_opt_string(row: &[Value], idx: usize) -> Result<Option<String>, StoreError> {
    let val = row
        .get(idx)
        .ok_or_else(|| StoreError::Query(format!("column {idx} out of bounds")))?;
    match val {
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) if string_is_corrupt(s) => Err(StoreError::CorruptValue {
            column: idx,
            reason: "embedded NUL byte (storage-engine partial-scan corruption)".to_string(),
        }),
        Value::String(s) => Ok(Some(s.clone())),
        Value::Null(_) => Ok(None),
        other => Err(StoreError::Query(format!(
            "expected String at column {idx}, got {other:?}"
        ))),
    }
}

fn extract_i64(row: &[Value], idx: usize) -> Result<i64, StoreError> {
    let val = row
        .get(idx)
        .ok_or_else(|| StoreError::Query(format!("column {idx} out of bounds")))?;
    match val {
        Value::Int64(n) => Ok(*n),
        Value::Null(_) => Ok(0),
        other => Err(StoreError::Query(format!(
            "expected Int64 at column {idx}, got {other:?}"
        ))),
    }
}

fn extract_f64(row: &[Value], idx: usize) -> Result<f64, StoreError> {
    let val = row
        .get(idx)
        .ok_or_else(|| StoreError::Query(format!("column {idx} out of bounds")))?;
    match val {
        Value::Double(n) => Ok(*n),
        Value::Float(n) => Ok(*n as f64),
        Value::Int64(n) => Ok(*n as f64),
        Value::Null(_) => Ok(0.0),
        other => Err(StoreError::Query(format!(
            "expected numeric at column {idx}, got {other:?}"
        ))),
    }
}

fn parse_symbol_kind(s: &str) -> SymbolKind {
    match s {
        "Function" => SymbolKind::Function,
        "Class" => SymbolKind::Class,
        "Method" => SymbolKind::Method,
        "Interface" => SymbolKind::Interface,
        "Trait" => SymbolKind::Trait,
        "Enum" => SymbolKind::Enum,
        "Module" => SymbolKind::Module,
        "Extension" => SymbolKind::Extension,
        "Constant" => SymbolKind::Constant,
        "Property" => SymbolKind::Property,
        "TypeAlias" => SymbolKind::TypeAlias,
        "Variable" => SymbolKind::Variable,
        other => {
            tracing::warn!("unknown SymbolKind '{}', falling back to Function", other);
            SymbolKind::Function
        }
    }
}

/// Parse the `visibility` column back into a [`Visibility`].
///
/// nw-291: an empty value is what a row written before the column existed reads
/// back as, and what a symbol the parser could not classify writes. Both mean
/// "not stated", which is exactly `Inferred` — so the pre-migration behaviour
/// is preserved without pretending an unknown value is `Public`.
fn parse_visibility(s: &str) -> Visibility {
    match s {
        "public" => Visibility::Public,
        "internal" => Visibility::Internal,
        "protected" => Visibility::Protected,
        "private" => Visibility::Private,
        _ => Visibility::Inferred,
    }
}

fn parse_entry_point_kind(s: &str) -> Option<EntryPointKind> {
    match s {
        "main" => Some(EntryPointKind::Main),
        "http_handler" => Some(EntryPointKind::HttpHandler),
        "event_listener" => Some(EntryPointKind::EventListener),
        "test_entry" => Some(EntryPointKind::TestEntry),
        "lambda_handler" => Some(EntryPointKind::LambdaHandler),
        "cron_job" => Some(EntryPointKind::CronJob),
        "cli_command" => Some(EntryPointKind::CliCommand),
        "module_init" => Some(EntryPointKind::ModuleInit),
        _ => None,
    }
}

/// Build a Symbol from a query row with columns:
/// uid, name, kind, repo_uid, file_path, start_line, end_line, signature, summary, content_hash, pagerank_score, is_entry_point, entry_point_kind
pub(crate) fn row_to_symbol(row: &[Value]) -> Result<Symbol, StoreError> {
    let uid = extract_string(row, 0)?;
    let name = extract_string(row, 1)?;
    let kind_str = extract_string(row, 2)?;
    let kind = parse_symbol_kind(&kind_str);
    let repo_uid = extract_string(row, 3)?;
    let file_path = extract_string(row, 4)?;
    let start_line = u32::try_from(extract_i64(row, 5)?).unwrap_or(0);
    let end_line = u32::try_from(extract_i64(row, 6)?).unwrap_or(0);
    let signature = extract_string(row, 7)?;
    let summary = extract_opt_string(row, 8)?;
    let content_hash = extract_string(row, 9)?;
    let pagerank_score = extract_f64(row, 10)?;
    let iep_str = extract_string(row, 11).unwrap_or_default();
    let is_entry_point = iep_str == "true";
    let epk_str = extract_opt_string(row, 12).unwrap_or(None);
    let entry_point_kind = epk_str.as_deref().and_then(parse_entry_point_kind);
    // Column 13 (framework_hint) is optional: older queries that don't SELECT
    // it leave the row short, in which case `get` returns None.
    let framework_hint = row
        .get(13)
        .and_then(|_| extract_opt_string(row, 13).ok().flatten())
        .and_then(|s| parse_framework_hint(&s));
    // Column 14 (canonical_id) is optional: added in Phase 4 migration.
    let canonical_id = row
        .get(14)
        .and_then(|_| extract_opt_string(row, 14).ok().flatten())
        .filter(|s| !s.is_empty());
    // Column 15 (visibility) is optional: added by the nw-291 migration.
    let visibility = row
        .get(15)
        .and_then(|_| extract_opt_string(row, 15).ok().flatten())
        .map(|s| parse_visibility(&s))
        .unwrap_or(Visibility::Inferred);

    Ok(Symbol {
        uid,
        name,
        kind,
        repo_uid,
        file_path,
        start_line,
        end_line,
        signature,
        summary,
        content_hash,
        embedding: None,
        pagerank_score: Some(pagerank_score),
        is_entry_point,
        entry_point_kind,
        visibility,
        type_info: None,
        framework_hint,
        canonical_id,
    })
}

/// Parse a `"framework:role"` string (as stored in the `framework_hint`
/// column) back into a [`FrameworkHint`]. Empty / malformed values yield None.
fn parse_framework_hint(s: &str) -> Option<nestweaver_schema::FrameworkHint> {
    let (framework, role) = s.split_once(':')?;
    if framework.is_empty() {
        return None;
    }
    Some(nestweaver_schema::FrameworkHint {
        framework: framework.to_string(),
        role: role.to_string(),
    })
}

/// A symbol a called name may resolve to: (uid, repo uid, visibility).
pub type SymbolTarget = (String, String, Visibility);

/// A stored name-inferred cross-repo link: (source uid, target uid,
/// confidence, link type, evidence JSON).
pub type InferredCrossRepoLink = (String, String, f64, String, String);

pub(crate) const SYMBOL_COLUMNS: &str = "s.uid, s.name, s.kind, s.repo_uid, s.file_path, s.start_line, s.end_line, \
     s.signature, s.summary, s.content_hash, s.pagerank_score, s.is_entry_point, s.entry_point_kind, \
     s.framework_hint, s.canonical_id, s.visibility";

pub(crate) const NOTE_COLUMNS: &str = "n.uid, n.vault_uid, n.file_path, n.title, n.note_kind, \
     n.word_count, n.content_hash, n.frontmatter, n.created_at, n.modified_at, n.pagerank_score, \
     n.frontmatter_raw";

pub(crate) const HEADING_COLUMNS: &str = "h.uid, h.note_uid, h.level, h.text, h.slug, \
     h.start_line, h.end_line, h.content_hash";

pub(crate) const SECTION_COLUMNS: &str = "s.uid, s.note_uid, s.heading_uid, s.start_line, \
     s.end_line, s.text_hash, s.text_content, s.word_count, s.pagerank_score";

pub(crate) fn row_to_heading(row: &[Value]) -> Result<Heading, StoreError> {
    let uid = extract_string(row, 0)?;
    let note_uid = extract_string(row, 1)?;
    let level = u8::try_from(extract_i64(row, 2)?).unwrap_or(1);
    let text = extract_string(row, 3)?;
    let slug = extract_string(row, 4)?;
    let start_line = u32::try_from(extract_i64(row, 5)?).unwrap_or(0);
    let end_line = u32::try_from(extract_i64(row, 6)?).unwrap_or(0);
    let content_hash = extract_string(row, 7)?;
    Ok(Heading {
        uid,
        note_uid,
        level,
        text,
        slug,
        start_line,
        end_line,
        content_hash,
        embedding: None,
    })
}

pub(crate) fn row_to_section(row: &[Value]) -> Result<Section, StoreError> {
    let uid = extract_string(row, 0)?;
    let note_uid = extract_string(row, 1)?;
    let heading_uid = extract_opt_string(row, 2)?;
    let start_line = u32::try_from(extract_i64(row, 3)?).unwrap_or(0);
    let end_line = u32::try_from(extract_i64(row, 4)?).unwrap_or(0);
    let text_hash = extract_string(row, 5)?;
    let text_content = extract_string(row, 6)?;
    let word_count = u32::try_from(extract_i64(row, 7)?).unwrap_or(0);
    let pagerank_score = extract_f64(row, 8)?;
    Ok(Section {
        uid,
        note_uid,
        heading_uid,
        start_line,
        end_line,
        text_hash,
        text_content,
        word_count,
        pagerank_score: Some(pagerank_score),
    })
}

fn parse_note_kind(s: &str) -> NoteKind {
    match s {
        "General" => NoteKind::General,
        "PRD" => NoteKind::Prd,
        "Design" => NoteKind::Design,
        "Meeting" => NoteKind::Meeting,
        "Journal" => NoteKind::Journal,
        "AgentConfig" => NoteKind::AgentConfig,
        other => {
            tracing::warn!("unknown NoteKind '{}', falling back to General", other);
            NoteKind::General
        }
    }
}

/// Build a Note from a query row with columns:
/// uid, vault_uid, file_path, title, note_kind, word_count, content_hash,
/// frontmatter, created_at, modified_at, pagerank_score, frontmatter_raw
///
/// `frontmatter_raw` is APPENDED, not inserted next to `frontmatter`, so every
/// existing positional index in this function stays valid.
pub(crate) fn row_to_note(row: &[Value]) -> Result<Note, StoreError> {
    let uid = extract_string(row, 0)?;
    let vault_uid = extract_string(row, 1)?;
    let file_path = extract_string(row, 2)?;
    let title = extract_string(row, 3)?;
    let kind_str = extract_string(row, 4)?;
    let note_kind = parse_note_kind(&kind_str);
    let word_count = u32::try_from(extract_i64(row, 5)?).unwrap_or(0);
    let content_hash = extract_string(row, 6)?;
    let frontmatter = extract_opt_string(row, 7)?;
    let created_at = extract_opt_string(row, 8)?;
    let modified_at = extract_opt_string(row, 9)?;
    let pagerank_score = extract_f64(row, 10)?;
    // Absent on a database written before the column existed; `extract_opt_string`
    // maps both a missing value and the `''` migration default to `None`.
    let frontmatter_raw = row
        .get(11)
        .and_then(|_| extract_opt_string(row, 11).ok())
        .flatten();

    Ok(Note {
        uid,
        vault_uid,
        file_path,
        title,
        note_kind,
        word_count,
        content_hash,
        frontmatter,
        frontmatter_raw,
        created_at,
        modified_at,
        pagerank_score: Some(pagerank_score),
        embedding: None,
    })
}

pub(crate) struct SymbolDisplayFields {
    pub name: String,
    pub file_path: String,
    pub start_line: u32,
}

impl GraphStore {
    pub fn lookup_symbol(&self, uid: &str) -> Result<Symbol, StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (s:Symbol {{uid: $uid}}) RETURN {}", SYMBOL_COLUMNS);
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => row_to_symbol(&row),
            None => Err(StoreError::NotFound),
        }
    }

    /// Fetch multiple symbols in a single query, keyed by UID.
    ///
    /// Drives primary-key probes through one `UNWIND` query instead of N
    /// individual lookups.
    /// UIDs not found in the graph are simply absent from the returned map.
    /// Returns an empty map when `uids` is empty.
    pub fn batch_lookup_symbols(
        &self,
        uids: &[&str],
    ) -> Result<std::collections::HashMap<String, Symbol>, StoreError> {
        self.batch_lookup_symbols_impl(uids, false, SYMBOL_COLUMNS, |row| {
            let symbol = row_to_symbol(row)?;
            Ok((symbol.uid.clone(), symbol))
        })
    }

    /// Exact variant for trust-sensitive snapshots.
    ///
    /// In addition to using primary-key probes, this rejects duplicate
    /// requests, missing rows, unexpected rows, and duplicate result rows.
    pub(crate) fn batch_lookup_symbols_exact(
        &self,
        uids: &[&str],
    ) -> Result<std::collections::HashMap<String, Symbol>, StoreError> {
        self.batch_lookup_symbols_impl(uids, true, SYMBOL_COLUMNS, |row| {
            let symbol = row_to_symbol(row)?;
            Ok((symbol.uid.clone(), symbol))
        })
    }

    /// Hydrate exactly the fields returned by live impact traversal. A
    /// malformed full-symbol field, such as a signature, cannot affect them.
    pub(crate) fn batch_lookup_symbol_display_fields_exact(
        &self,
        uids: &[&str],
    ) -> Result<std::collections::HashMap<String, SymbolDisplayFields>, StoreError> {
        self.batch_lookup_symbols_impl(
            uids,
            true,
            "s.uid, s.name, s.file_path, s.start_line",
            |row| {
                let uid = extract_string(row, 0)?;
                let fields = SymbolDisplayFields {
                    name: extract_string(row, 1)?,
                    file_path: extract_string(row, 2)?,
                    start_line: u32::try_from(extract_i64(row, 3)?).unwrap_or(0),
                };
                Ok((uid, fields))
            },
        )
    }

    fn batch_lookup_symbols_impl<T>(
        &self,
        uids: &[&str],
        require_exact: bool,
        columns: &str,
        decode: impl Fn(&[Value]) -> Result<(String, T), StoreError>,
    ) -> Result<std::collections::HashMap<String, T>, StoreError> {
        if uids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let expected = if require_exact {
            let mut expected = std::collections::HashSet::with_capacity(uids.len());
            for uid in uids {
                if !expected.insert(*uid) {
                    return Err(StoreError::Query(format!(
                        "batch_lookup_symbols_exact: duplicate requested UID {uid}"
                    )));
                }
            }
            Some(expected)
        } else {
            None
        };
        let conn = self.conn()?;
        // Drive PRIMARY-KEY point lookups via UNWIND rather than a
        // `WHERE s.uid IN [...]` scan-with-filter. Two reasons:
        //   1. Correctness: the storage engine's partial sequential string
        //      scans can return garbled non-PK string values after
        //      delete+checkpoint cycles (re-indexing), while primary-key point
        //      lookups return correct values for the same rows. Driving the
        //      lookup through the PK index is what keeps names/paths intact.
        //   2. Speed: N index probes inside one query plan instead of a
        //      filtered scan or a separately planned query per UID.
        let in_list: String = uids
            .iter()
            .map(|u| format!("'{}'", u.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!(
            "UNWIND [{}] AS want_uid \
             MATCH (s:Symbol {{uid: want_uid}}) RETURN {columns}",
            in_list
        );
        let result = conn
            .query(&q)
            .map_err(|e| StoreError::Query(format!("batch_lookup_symbols: {e}")))?;
        let mut map = std::collections::HashMap::with_capacity(uids.len());
        for row in result {
            let (uid, value) = decode(&row)?;
            if let Some(expected) = &expected
                && !expected.contains(uid.as_str())
            {
                return Err(StoreError::Query(format!(
                    "batch_lookup_symbols_exact: unexpected symbol UID {uid}"
                )));
            }
            if map.insert(uid.clone(), value).is_some() && require_exact {
                return Err(StoreError::Query(format!(
                    "batch_lookup_symbols_exact: duplicate result row for {uid}"
                )));
            }
        }
        if expected.is_some() {
            for uid in uids {
                if !map.contains_key(*uid) {
                    return Err(StoreError::Query(format!(
                        "batch_lookup_symbols_exact: missing symbol UID {uid}"
                    )));
                }
            }
        }
        Ok(map)
    }

    pub fn lookup_symbols_by_name(&self, name: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.name = $name RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![("name", Value::String(name.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// nw-113: name lookup that honours a `file::name`, `Class::method` or
    /// `file::Class::method` qualifier.
    ///
    /// A spec that is itself a stored name resolves as one. Otherwise the
    /// last segment is looked up and the qualifiers narrow it, read as a
    /// file (an exact repo-relative path, a path suffix such as `wsgi.py`,
    /// or a suffix without its extension such as `conftest`) followed by a
    /// `MEMBER_OF` container chain, or as a container chain alone
    /// ([`nestweaver_schema::QualifiedSpec::select`]). Both readings are
    /// kept, so a class name that is also a file stem is ambiguous rather
    /// than silently answered by the file. A qualifier that names neither
    /// is not found: a strict lookup never falls back to the last segment,
    /// which answered `Foo::qux` with another class's `qux`.
    pub fn lookup_symbols_by_spec(&self, spec: &str) -> Result<Vec<Symbol>, StoreError> {
        let exact = self.lookup_symbols_by_name(spec)?;
        let Some(qualified) =
            nestweaver_schema::QualifiedSpec::parse(spec).filter(|_| exact.is_empty())
        else {
            return Ok(exact);
        };
        let candidates = self.lookup_symbols_by_name(qualified.name)?;
        if candidates.is_empty() {
            return Ok(candidates);
        }
        let chains = self.symbol_container_chains(&candidates, qualified.max_container_depth())?;
        Ok(qualified.select(candidates, |uid| {
            chains.get(uid).map_or(&[][..], Vec::as_slice)
        }))
    }

    /// [`Self::container_chains`] for `symbols`, with a Go method's receiver
    /// type as its container when it has no `MEMBER_OF` edge (QA #5: Go
    /// declares methods outside their type, so `UUID::String` named
    /// nothing). Use this wherever the symbols are already in hand.
    pub fn symbol_container_chains(
        &self,
        symbols: &[Symbol],
        depth: usize,
    ) -> Result<HashMap<String, Vec<String>>, StoreError> {
        let uids: Vec<&str> = symbols.iter().map(|s| s.uid.as_str()).collect();
        let mut chains = self.container_chains(&uids, depth)?;
        if depth > 0 {
            for symbol in symbols {
                if chains
                    .get(&symbol.uid)
                    .is_some_and(|chain| !chain.is_empty())
                {
                    continue;
                }
                if let Some(receiver) =
                    nestweaver_schema::go_receiver_type(&symbol.file_path, &symbol.signature)
                {
                    chains.insert(symbol.uid.clone(), vec![receiver.to_string()]);
                }
            }
        }
        Ok(chains)
    }

    /// Each symbol's `MEMBER_OF` container names, innermost first, up to
    /// `depth` levels. A symbol with no container maps to an empty chain (or
    /// is absent). When a symbol has several containers the one with the
    /// smallest UID is followed, so the answer is deterministic.
    pub fn container_chains(
        &self,
        uids: &[&str],
        depth: usize,
    ) -> Result<HashMap<String, Vec<String>>, StoreError> {
        let mut chains: HashMap<String, Vec<String>> = HashMap::new();
        // (origin uid, uid whose parent is fetched next)
        let mut frontier: Vec<(String, String)> = uids
            .iter()
            .map(|uid| (uid.to_string(), uid.to_string()))
            .collect();
        for _ in 0..depth {
            if frontier.is_empty() {
                break;
            }
            let mut wanted: Vec<&str> = frontier.iter().map(|(_, at)| at.as_str()).collect();
            wanted.sort_unstable();
            wanted.dedup();
            let parents = self.member_of_parents(&wanted)?;
            frontier = frontier
                .into_iter()
                .filter_map(|(origin, at)| {
                    let (parent_uid, parent_name) = parents.get(&at)?;
                    chains
                        .entry(origin.clone())
                        .or_default()
                        .push(parent_name.clone());
                    Some((origin, parent_uid.clone()))
                })
                .collect();
        }
        Ok(chains)
    }

    /// `uid -> (parent uid, parent name)` over `MEMBER_OF`, for `uids`.
    fn member_of_parents(
        &self,
        uids: &[&str],
    ) -> Result<HashMap<String, (String, String)>, StoreError> {
        let mut parents: HashMap<String, (String, String)> = HashMap::new();
        if uids.is_empty() {
            return Ok(parents);
        }
        let conn = self.conn()?;
        let q = "UNWIND $uids AS want_uid \
                 MATCH (s:Symbol {uid: want_uid})-[:MEMBER_OF]->(p:Symbol) \
                 RETURN s.uid, p.uid, p.name";
        for chunk in uids.chunks(512) {
            let mut stmt = conn
                .prepare(q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let list = Value::List(
                lbug::LogicalType::String,
                chunk
                    .iter()
                    .map(|uid| Value::String(uid.to_string()))
                    .collect(),
            );
            let result = conn
                .execute(&mut stmt, vec![("uids", list)])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            for row in result {
                let child = extract_string(&row, 0)?;
                let parent_uid = extract_string(&row, 1)?;
                let parent_name = extract_string(&row, 2)?;
                match parents.get(&child) {
                    Some((kept, _)) if *kept <= parent_uid => {}
                    _ => {
                        parents.insert(child, (parent_uid, parent_name));
                    }
                }
            }
        }
        Ok(parents)
    }

    /// `(uid, repo_uid, visibility)` of every symbol whose name is in
    /// `names`, keyed by name, from ONE scan of the Symbol table.
    ///
    /// `lookup_symbols_by_name` scans the table once per name (the name is
    /// not indexed), which a whole-graph pass over tens of thousands of
    /// called names cannot afford; this reads four columns per symbol once
    /// and keeps only the requested names.
    pub fn symbol_targets_by_names(
        &self,
        names: &HashSet<String>,
    ) -> Result<HashMap<String, Vec<SymbolTarget>>, StoreError> {
        let mut targets: HashMap<String, Vec<SymbolTarget>> = HashMap::new();
        if names.is_empty() {
            return Ok(targets);
        }
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (s:Symbol) RETURN s.name, s.uid, s.repo_uid, s.visibility")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        for row in result {
            let name = extract_string(&row, 0)?;
            if !names.contains(&name) {
                continue;
            }
            let visibility = extract_opt_string(&row, 3)?
                .map(|s| parse_visibility(&s))
                .unwrap_or(Visibility::Inferred);
            targets.entry(name).or_default().push((
                extract_string(&row, 1)?,
                extract_string(&row, 2)?,
                visibility,
            ));
        }
        Ok(targets)
    }

    pub fn list_repos(&self, instance_id: Option<&str>) -> Result<Vec<Repo>, StoreError> {
        let conn = self.conn()?;
        let cols = "r.uid, r.url, r.indexed_sha, r.staleness_commits_behind, r.instance_id, \
                    r.name, r.root_path";
        let result = if let Some(iid) = instance_id {
            let q = format!("MATCH (r:Repo) WHERE r.instance_id = $iid RETURN {cols}");
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            conn.execute(&mut stmt, vec![("iid", Value::String(iid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?
        } else {
            let q = format!("MATCH (r:Repo) RETURN {cols}");
            conn.query(&q)
                .map_err(|e| StoreError::Query(e.to_string()))?
        };
        let rows: Vec<Repo> = result
            .map(|row| {
                let uid = extract_string(&row, 0)?;
                let url = extract_string(&row, 1)?;
                let indexed_sha = extract_string(&row, 2)?;
                let staleness = u32::try_from(extract_i64(&row, 3)?).unwrap_or(0);
                let instance_id = extract_string(&row, 4)?;
                let name = extract_opt_string(&row, 5).unwrap_or(None);
                // Rows predating the migration hold '' — mapped to None.
                let root_path = extract_opt_string(&row, 6).unwrap_or(None);
                Ok(Repo {
                    uid,
                    url,
                    indexed_sha,
                    staleness_commits_behind: staleness,
                    instance_id,
                    name,
                    root_path,
                })
            })
            .collect::<Result<_, StoreError>>()?;

        // nw-043 instrumentation: a Repo row whose provenance doesn't match this
        // handle's DB is the isolation-anomaly signature. Debug builds trace every
        // listing with handle provenance so a recurrence in ANY suite (not just the
        // e2e guard) is attributable to a specific handle + path. Zero cost unless
        // RUST_LOG=nw043=trace.
        #[cfg(debug_assertions)]
        if let Some(db_path) = self.db_path() {
            for r in &rows {
                tracing::trace!(target: "nw043",
                    db = %db_path.display(), uid = %r.uid, url = %r.url,
                    "list_repos row provenance");
            }
        }

        Ok(rows)
    }

    pub fn list_services(&self, instance_id: Option<&str>) -> Result<Vec<Service>, StoreError> {
        let conn = self.conn()?;
        let svc_cols = "svc.uid, svc.name, svc.repo_uid, svc.summary, svc.summary_hash";
        let result = if let Some(iid) = instance_id {
            let q = format!(
                "MATCH (r:Repo {{instance_id: $iid}}) \
                 MATCH (svc:Service) WHERE svc.repo_uid = r.uid \
                 RETURN DISTINCT {svc_cols}"
            );
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            conn.execute(&mut stmt, vec![("iid", Value::String(iid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?
        } else {
            let q = format!("MATCH (svc:Service) RETURN {svc_cols}");
            conn.query(&q)
                .map_err(|e| StoreError::Query(e.to_string()))?
        };
        result
            .map(|row| {
                let uid = extract_string(&row, 0)?;
                let name = extract_string(&row, 1)?;
                let repo_uid = extract_string(&row, 2)?;
                let summary = extract_opt_string(&row, 3)?;
                let summary_hash = extract_opt_string(&row, 4)?;
                Ok(Service {
                    uid,
                    name,
                    repo_uid,
                    summary,
                    summary_hash,
                    embedding: None,
                })
            })
            .collect()
    }

    /// Returns all Symbol nodes that have a CALLS edge pointing TO `uid`.
    pub fn callers_of(&self, uid: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol)-[:CALLS]->(t:Symbol {{uid: $uid}}) RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Fetch caller and callee names for many symbols with a constant number
    /// of query plans.
    ///
    /// Summary generation only needs names, not fully hydrated symbols. This
    /// avoids issuing one inbound query plus three outbound queries per symbol
    /// while retaining the same CALLS/IMPORTS/CROSS_REPO_LINK semantics as
    /// [`callers_of`](Self::callers_of) and [`callees_of`](Self::callees_of).
    pub fn summary_adjacency_by_uid(
        &self,
        uids: &[String],
    ) -> Result<SummaryAdjacency, StoreError> {
        let mut adjacency = HashMap::with_capacity(uids.len());
        for uid in uids {
            adjacency
                .entry(uid.clone())
                .or_insert_with(|| (Vec::new(), Vec::new()));
        }
        if uids.is_empty() {
            return Ok(adjacency);
        }

        let in_list = uids
            .iter()
            .map(|uid| format!("'{}'", uid.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        let conn = self.conn()?;

        let callers_query = format!(
            "UNWIND [{in_list}] AS want_uid \
             MATCH (caller:Symbol)-[:CALLS]->(target:Symbol {{uid: want_uid}}) \
             RETURN target.uid, caller.name, caller.file_path"
        );
        let callers = conn
            .query(&callers_query)
            .map_err(|error| StoreError::Query(format!("summary callers batch: {error}")))?;
        for row in callers {
            let uid = extract_string(&row, 0)?;
            let name = extract_string(&row, 1)?;
            // nw-113: an owner caller reads `path::<module>`, never bare.
            let name = nestweaver_schema::symbol_display_name(&name, &extract_string(&row, 2)?)
                .into_owned();
            if let Some((names, _)) = adjacency.get_mut(&uid) {
                names.push(name);
            }
        }

        for edge_type in ["CALLS", "IMPORTS", "CROSS_REPO_LINK"] {
            let callees_query = format!(
                "UNWIND [{in_list}] AS want_uid \
                 MATCH (source:Symbol {{uid: want_uid}})-[:{edge_type}]->(target:Symbol) \
                 RETURN source.uid, target.name"
            );
            let callees = conn.query(&callees_query).map_err(|error| {
                StoreError::Query(format!("summary {edge_type} batch: {error}"))
            })?;
            for row in callees {
                let uid = extract_string(&row, 0)?;
                let name = extract_string(&row, 1)?;
                if let Some((_, names)) = adjacency.get_mut(&uid)
                    && !names.contains(&name)
                {
                    names.push(name);
                }
            }
        }

        for (callers, callees) in adjacency.values_mut() {
            callers.sort();
            callers.dedup();
            callees.sort();
        }
        Ok(adjacency)
    }

    /// Returns the set of service UIDs that have at least one caller whose
    /// `file_path` contains "test" or "spec" (case-insensitive). Used by the
    /// gaps endpoint to compute the untested-services set in a single query
    /// instead of N individual `callers_of` calls.
    pub fn tested_service_uids(&self) -> Result<HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (caller:Symbol)-[:CALLS]->(callee:Symbol)\
                 <-[:SERVICE_HAS_SYMBOL]-(svc:Service) \
                 RETURN svc.uid, caller.file_path";
        let result = conn
            .query(q)
            .map_err(|e| StoreError::Query(e.to_string()))?;

        let mut tested = HashSet::new();
        for row in result {
            let svc_uid = extract_string(&row, 0)?;
            let file_path = extract_string(&row, 1)?;
            let lc = file_path.to_lowercase();
            if lc.contains("test") || lc.contains("spec") {
                tested.insert(svc_uid);
            }
        }
        Ok(tested)
    }

    /// The symbols a service owns, via `SERVICE_HAS_SYMBOL`.
    ///
    /// nw-311: `service-summary --help` says "Show a service summary with entry
    /// points" and no code path anywhere ever looked for one — `Service` has six
    /// fields and none of them is an entry point. The data was one query away
    /// the whole time: the edge is written at `write.rs` and `Symbol` already
    /// carries `is_entry_point`/`entry_point_kind`. Filtering happens in the
    /// caller so this stays the general traversal.
    pub fn symbols_in_service(&self, service_uid: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (svc:Service {{uid: $uid}})-[:SERVICE_HAS_SYMBOL]->(s:Symbol) RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("uid", Value::String(service_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Look up a symbol by its canonical_id (Phase 4 cross-boundary matching).
    /// Returns `None` if no symbol has this canonical_id.
    pub fn symbol_by_canonical_id(&self, canonical_id: &str) -> Result<Option<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.canonical_id = $cid RETURN {} LIMIT 1",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![("cid", Value::String(canonical_id.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => Ok(Some(row_to_symbol(&row)?)),
            None => Ok(None),
        }
    }

    /// Return ALL symbols matching a canonical_id (not just the first).
    /// Used by cross-repo impact analysis where the same canonical_id
    /// appears in multiple repos (e.g., a shared interface).
    pub fn find_symbols_by_canonical_id(
        &self,
        canonical_id: &str,
    ) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.canonical_id = $cid RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("cid", Value::String(canonical_id.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Find a symbol by name and file path. Used as a fallback when
    /// canonical_id lookup fails (e.g., repo URL mismatch between the
    /// diff analysis and the indexed graph).
    pub fn find_symbol_by_name_and_file(
        &self,
        name: &str,
        file_path: &str,
    ) -> Result<Option<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.name = $name AND s.file_path = $fp RETURN {} LIMIT 1",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![
                    ("name", Value::String(name.to_string())),
                    ("fp", Value::String(file_path.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => Ok(Some(row_to_symbol(&row)?)),
            None => Ok(None),
        }
    }

    /// Returns all Symbol nodes that have any incoming edge (CALLS, IMPORTS,
    /// EXTENDS_SYM, IMPLEMENTS_SYM, INCLUDES_SYM) pointing TO `uid`.
    /// Used by impact analysis for SymbolRemoved/ExportRemoved changes.
    pub fn references_to(&self, uid: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let edge_types = [
            "CALLS",
            "IMPORTS",
            "EXTENDS_SYM",
            "IMPLEMENTS_SYM",
            "INCLUDES_SYM",
            // Cross-repo consumers must surface in impact analysis so pre-push /
            // ImpactAnalysis reports breaking changes across repo boundaries.
            "CROSS_REPO_LINK",
        ];
        let mut all: Vec<Symbol> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for et in &edge_types {
            let q = format!(
                "MATCH (s:Symbol)-[:{}]->(t:Symbol {{uid: $uid}}) RETURN {}",
                et, SYMBOL_COLUMNS
            );
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let result = conn
                .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            for row in result {
                let sym = row_to_symbol(&row)?;
                if seen.insert(sym.uid.clone()) {
                    all.push(sym);
                }
            }
        }
        Ok(all)
    }

    /// Returns the set of file paths (within `repo_uid`) that contain at least
    /// one symbol with a cross-file resolved edge pointing INTO a symbol in
    /// `file_path`. In other words, the 1-hop reverse-dependents of `file_path`.
    ///
    /// Only cross-file edges are considered: edges whose source and target live
    /// in the same file are excluded (`s.file_path <> $fp`), so the result never
    /// contains `file_path` itself. `MEMBER_OF` (structural, intra-file) and
    /// `CROSS_REPO_LINK` (cross-repo, handled separately) are not traversed.
    ///
    /// Used by incremental re-resolution to find files whose resolved edges may
    /// need to be rebuilt after `file_path` changes.
    pub fn files_referencing_file(
        &self,
        repo_uid: &str,
        file_path: &str,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let edge_types = [
            "CALLS",
            "IMPORTS",
            "EXTENDS_SYM",
            "IMPLEMENTS_SYM",
            "INCLUDES_SYM",
            "USES",
            "ACCESSES",
        ];
        let mut files: std::collections::HashSet<String> = std::collections::HashSet::new();
        for et in &edge_types {
            let q = format!(
                "MATCH (s:Symbol)-[:{et}]->(t:Symbol) \
                 WHERE t.repo_uid = $repo AND t.file_path = $fp AND s.file_path <> $fp \
                 RETURN DISTINCT s.file_path"
            );
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let result = conn
                .execute(
                    &mut stmt,
                    vec![
                        ("repo", Value::String(repo_uid.to_string())),
                        ("fp", Value::String(file_path.to_string())),
                    ],
                )
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            for row in result {
                let path = extract_string(&row, 0)?;
                if !path.is_empty() {
                    files.insert(path);
                }
            }
        }
        Ok(files)
    }

    /// Returns all Symbol nodes that have an IMPORTS edge pointing TO `uid`.
    /// Used by impact analysis for SymbolRenamed changes.
    pub fn importers_of(&self, uid: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol)-[:IMPORTS]->(t:Symbol {{uid: $uid}}) RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Returns all CROSS_REPO_LINK edges in the graph, up to `limit` rows.
    ///
    /// Each row includes the source and target symbol names plus their repo UIDs
    /// so callers can group by (source_repo_uid, target_repo_uid) without
    /// performing additional lookups. Capped at 200 to avoid flooding a guide.
    pub fn list_all_cross_repo_links(&self, limit: usize) -> Result<Vec<CrossRepoRef>, StoreError> {
        let conn = self.conn()?;
        // KuzuDB does not support LIMIT with a bound parameter — embed the
        // integer directly (safe: it's a usize from caller code, not user input).
        let q = format!(
            "MATCH (s:Symbol)-[r:CROSS_REPO_LINK]->(t:Symbol) \
             RETURN s.uid, s.name, s.repo_uid, t.uid, t.name, t.repo_uid, r.link_type, r.confidence \
             LIMIT {limit}"
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result
            .map(|row| {
                let source_uid = extract_string(&row, 0)?;
                let source_name = extract_string(&row, 1)?;
                let source_repo_uid = extract_string(&row, 2)?;
                let target_uid = extract_string(&row, 3)?;
                let target_name = extract_string(&row, 4)?;
                let target_repo_uid = extract_string(&row, 5)?;
                let link_type = extract_string(&row, 6)?;
                let confidence = extract_f64(&row, 7)? as f32;
                Ok(CrossRepoRef {
                    source_uid,
                    source_name,
                    source_repo_uid: Some(source_repo_uid),
                    target_uid,
                    target_name,
                    target_repo_uid: Some(target_repo_uid),
                    link_type,
                    confidence,
                })
            })
            .collect()
    }

    /// Every name-inferred cross-repo link (evidence kinds
    /// `cross_repo_name_match` / `cross_repo_name_import_corroborated`) as
    /// `(source uid, target uid, confidence, link type, evidence JSON)`, in
    /// no particular order: the set
    /// [`GraphStore::replace_inferred_cross_repo_links`] replaces, so a
    /// caller can tell whether a replacement would change anything.
    pub fn list_inferred_cross_repo_links(&self) -> Result<Vec<InferredCrossRepoLink>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (s:Symbol)-[r:CROSS_REPO_LINK]->(t:Symbol) \
                 WHERE r.evidence CONTAINS 'cross_repo_name_' \
                 RETURN s.uid, t.uid, r.confidence, r.link_type, r.evidence";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result
            .map(|row| {
                Ok((
                    extract_string(&row, 0)?,
                    extract_string(&row, 1)?,
                    extract_f64(&row, 2)?,
                    extract_string(&row, 3)?,
                    extract_string(&row, 4)?,
                ))
            })
            .collect()
    }

    /// Returns cross-repo link edges originating from or pointing to `uid`.
    pub fn cross_repo_links(&self, uid: &str) -> Result<Vec<CrossRepoRef>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (s:Symbol {uid: $uid})-[r:CROSS_REPO_LINK]->(t:Symbol) \
             RETURN s.uid, s.name, t.uid, t.name, r.link_type, r.confidence";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result
            .map(|row| {
                let source_uid = extract_string(&row, 0)?;
                let source_name = extract_string(&row, 1)?;
                let target_uid = extract_string(&row, 2)?;
                let target_name = extract_string(&row, 3)?;
                let link_type = extract_string(&row, 4)?;
                let confidence = extract_f64(&row, 5)? as f32;
                Ok(CrossRepoRef {
                    source_uid,
                    source_name,
                    source_repo_uid: None,
                    target_uid,
                    target_name,
                    target_repo_uid: None,
                    link_type,
                    confidence,
                })
            })
            .collect()
    }

    /// Returns (uid, kind) tuples for all symbols with `name` in the given repo.
    /// Lighter than `lookup_symbols_by_name` when the repo scope is known.
    pub fn lookup_symbols_by_name_in_repo(
        &self,
        name: &str,
        repo_uid: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (s:Symbol) WHERE s.name = $name AND s.repo_uid = $repo \
                 RETURN s.uid, s.kind";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![
                    ("name", Value::String(name.to_string())),
                    ("repo", Value::String(repo_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        let mut rows = Vec::new();
        for row in result {
            let uid = extract_string(&row, 0)?;
            let kind = extract_string(&row, 1)?;
            rows.push((uid, kind));
        }
        Ok(rows)
    }

    /// Returns (uid, name, kind) tuples for all symbols belonging to `repo_uid`.
    /// Lighter than `lookup_symbols_by_repo` — skips file_path, signature, etc.
    /// Used by cross-repo symbol-level matching in the engine.
    pub fn symbol_lite_by_repo(
        &self,
        repo_uid: &str,
    ) -> Result<Vec<(String, String, String)>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (s:Symbol) WHERE s.repo_uid = $repo RETURN s.uid, s.name, s.kind";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("repo", Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        let mut rows = Vec::new();
        for row in result {
            let uid = extract_string(&row, 0)?;
            let name = extract_string(&row, 1)?;
            let kind = extract_string(&row, 2)?;
            rows.push((uid, name, kind));
        }
        Ok(rows)
    }

    /// Returns just the symbol names for a given repo — lighter than loading full Symbol objects.
    pub fn symbol_names_by_repo(&self, repo_uid: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (s:Symbol) WHERE s.repo_uid = $repo RETURN s.name";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("repo", Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        Ok(result
            .filter_map(|row| match row.first() {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect())
    }

    /// Returns all Symbol nodes that belong to the given repo (by `repo_uid`).
    pub fn lookup_symbols_by_repo(&self, repo_uid: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.repo_uid = $repo RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("repo", Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Batch primary-key-oriented symbol hydration for derived-index hits.
    pub fn lookup_symbols_by_uids(&self, uids: &[String]) -> Result<Vec<Symbol>, StoreError> {
        // nw-141: drive this through the primary-key index, NOT a filtered scan.
        // A disjunction of equality predicates ("uid = $a OR uid = $b OR ...")
        // is one non-EQUALS predicate to the planner, so it is never rewritten
        // into a PRIMARY_KEY_SCAN and each chunk degenerates to a full table
        // scan — cost tracked table size rather than result size (16.9s to
        // hydrate from a 193k-row Symbol table for a <1KB result).
        //
        // UNWIND + a property-map match binds to a single EQUALS per element,
        // which IS index-accelerated: N probes inside one query plan. This
        // mirrors batch_lookup_symbols_impl above, which also documents the
        // correctness reason — filtered scans can return garbled non-PK string
        // values after delete+checkpoint cycles, while PK point lookups do not.
        const CHUNK: usize = 256;
        let conn = self.conn()?;
        let mut symbols = Vec::with_capacity(uids.len());
        for chunk in uids.chunks(CHUNK) {
            if chunk.is_empty() {
                continue;
            }
            let in_list: String = chunk
                .iter()
                .map(|u| format!("'{}'", u.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "UNWIND [{}] AS want_uid \
                 MATCH (s:Symbol {{uid: want_uid}}) RETURN {}",
                in_list, SYMBOL_COLUMNS
            );
            let rows = conn
                .query(&query)
                .map_err(|error| StoreError::Query(format!("symbol UID batch: {error}")))?;
            symbols.extend(
                rows.map(|row| row_to_symbol(&row))
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        Ok(symbols)
    }

    /// Like [`lookup_symbols_by_repo`] but on an externally-provided connection
    /// (for use inside an open transaction).
    pub fn lookup_symbols_by_repo_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<Vec<Symbol>, StoreError> {
        let safe_repo = repo_uid.replace('\'', "\\'");
        let rows = conn
            .query(&format!(
                "MATCH (s:Symbol) WHERE s.repo_uid = '{safe_repo}' RETURN {SYMBOL_COLUMNS}"
            ))
            .map_err(|e| StoreError::Query(format!("lookup_symbols_by_repo_on: {e}")))?;
        rows.map(|row| row_to_symbol(&row)).collect()
    }

    /// Returns all Symbol nodes whose `file_path` property matches `file_path`.
    pub fn symbols_in_file(&self, file_path: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.file_path = $path RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("path", Value::String(file_path.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Symbols in `file_path` scoped to a single repo. In a unified multi-repo
    /// graph, identical relative paths (e.g. `src/main.rs`) exist in many repos;
    /// this avoids conflating them by also matching `repo_uid`.
    pub fn symbols_in_file_in_repo(
        &self,
        file_path: &str,
        repo_uid: &str,
    ) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (s:Symbol) WHERE s.file_path = $path AND s.repo_uid = $repo RETURN {}",
            SYMBOL_COLUMNS
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![
                    ("path", Value::String(file_path.to_string())),
                    ("repo", Value::String(repo_uid.to_string())),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    // ── Brain extension: markdown node reads ────────────────────────────────

    /// List all Vault nodes, optionally filtered by instance ID.
    pub fn list_vaults(&self, instance_id: Option<&str>) -> Result<Vec<Vault>, StoreError> {
        let conn = self.conn()?;
        let cols = "v.uid, v.name, v.root_path, v.instance_id";
        let result = if let Some(iid) = instance_id {
            let q = format!("MATCH (v:Vault) WHERE v.instance_id = $iid RETURN {cols}");
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            conn.execute(&mut stmt, vec![("iid", Value::String(iid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?
        } else {
            let q = format!("MATCH (v:Vault) RETURN {cols}");
            conn.query(&q)
                .map_err(|e| StoreError::Query(e.to_string()))?
        };
        result
            .map(|row| {
                Ok(Vault {
                    uid: extract_string(&row, 0)?,
                    name: extract_source_display_name(&row, 1)?,
                    root_path: extract_string(&row, 2)?,
                    instance_id: extract_string(&row, 3)?,
                })
            })
            .collect()
    }

    /// List all Note nodes, optionally filtered by vault UID.
    ///
    /// Corrupt rows are skipped (nw-335). A caller that states a TOTAL over
    /// notes, or claims to have covered every note, must use
    /// [`Self::list_notes_with_integrity`] instead — this signature cannot tell
    /// it that rows were dropped.
    pub fn list_notes(&self, vault_uid: Option<&str>) -> Result<Vec<Note>, StoreError> {
        Ok(self.list_notes_with_integrity(vault_uid)?.0)
    }

    /// Page of Note nodes, optionally filtered by vault UID.
    ///
    /// `limit` is applied in Cypher (`LIMIT` is inlined — Ladybug/Kuzu does not
    /// bind LIMIT) so a catalog caller does not materialize the whole vault.
    /// `offset` is applied after the scan of `offset + limit` rows; SKIP is not
    /// assumed. Same corrupt-row policy as [`Self::list_notes`].
    ///
    /// nw-648: a paged scan is ordered by uid. Unordered, `LIMIT` returned
    /// whichever rows the engine produced first, so page 2 of a vault was not
    /// guaranteed to be the rows page 1 left out.
    pub fn list_notes_page(
        &self,
        vault_uid: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Note>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let fetch = offset.saturating_add(limit);
        Ok(self
            .list_notes_scan(vault_uid, Some(fetch))?
            .0
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect())
    }

    /// [`Self::list_notes`] plus what the scan actually covered.
    pub fn list_notes_with_integrity(
        &self,
        vault_uid: Option<&str>,
    ) -> Result<(Vec<Note>, ScanIntegrity), StoreError> {
        self.list_notes_scan(vault_uid, None)
    }

    fn list_notes_scan(
        &self,
        vault_uid: Option<&str>,
        limit: Option<usize>,
    ) -> Result<(Vec<Note>, ScanIntegrity), StoreError> {
        let conn = self.conn()?;
        // KuzuDB does not support LIMIT with a bound parameter — embed the
        // integer directly (safe: it's a usize from caller code, not user input).
        let limit_clause = match limit {
            Some(n) => format!(" ORDER BY n.uid LIMIT {n}"),
            None => String::new(),
        };
        let result = if let Some(vid) = vault_uid {
            let q = format!(
                "MATCH (n:Note) WHERE n.vault_uid = $vid RETURN {NOTE_COLUMNS}{limit_clause}"
            );
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            conn.execute(&mut stmt, vec![("vid", Value::String(vid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?
        } else {
            let q = format!("MATCH (n:Note) RETURN {NOTE_COLUMNS}{limit_clause}");
            conn.query(&q)
                .map_err(|e| StoreError::Query(e.to_string()))?
        };
        collect_tolerating_corrupt(result.map(|row| row_to_note(&row)), "list_notes")
    }

    /// nw-366. Does this note predate frontmatter indexing?
    ///
    /// `frontmatter_raw` was added by `ALTER TABLE ... ADD ... DEFAULT ''`
    /// (`db.rs`, the `ColumnMigration` for `Note.frontmatter_raw`), which
    /// populates the COLUMN and not the DATA. Every note indexed by 8.0.0
    /// therefore reads back empty, and BOTH regex collectors `continue` past
    /// it (`regex.rs`, the corpus-wide and dirty-scope Frontmatter arms) — so
    /// an upgrader who does not re-index keeps nw-298's symptom on a binary
    /// that contains the fix, with nothing anywhere saying so.
    ///
    /// The pair below is a PROOF, not a heuristic. This binary writes
    /// `frontmatter` only from a parsed map, and the map is parsed FROM
    /// `frontmatter_raw`, so non-empty JSON with empty raw cannot be produced
    /// by any current write path. The three non-instances all fall out of the
    /// same predicate and are pinned by test:
    ///
    /// * a note with genuinely no frontmatter has BOTH empty and is not a
    ///   deficit — otherwise this fires on every plain note and means nothing;
    /// * a note written by this binary has both and is not counted;
    /// * unparseable YAML sets `raw` and leaves `frontmatter` `None`, which is
    ///   the REVERSE pair and also not counted.
    ///
    /// Shared rather than restated: `brain status` renders this on two routes
    /// (daemon-served JSON and the direct read) and the MCP payload emits it.
    /// Three restatements of one predicate is how the twin class recurs.
    pub fn note_predates_frontmatter_indexing(note: &Note) -> bool {
        note.frontmatter.as_deref().is_some_and(|fm| !fm.is_empty())
            && note
                .frontmatter_raw
                .as_deref()
                .is_none_or(|raw| raw.is_empty())
    }

    /// How many notes in this vault (or the whole graph) predate frontmatter
    /// indexing — see [`Self::note_predates_frontmatter_indexing`].
    ///
    /// Deliberately built on [`Self::list_notes_with_integrity`] rather than a
    /// second Cypher predicate: a count derived from a scan that came back
    /// SHORT is not a count, and the `Err` is the honest answer. A caller that
    /// swallowed it would report `0` — "you have no deficit" — over a corpus it
    /// could not read, which is the CWE-390 shape this file exists to refuse.
    pub fn count_notes_predating_frontmatter_indexing(
        &self,
        vault_uid: Option<&str>,
    ) -> Result<usize, StoreError> {
        let (notes, integrity) = self.list_notes_with_integrity(vault_uid)?;
        if let Some(disclosure) = integrity.disclosure() {
            return Err(StoreError::Query(format!(
                "frontmatter-backfill deficit is not countable over an incomplete \
                 note scan: {disclosure}"
            )));
        }
        Ok(notes
            .iter()
            .filter(|note| Self::note_predates_frontmatter_indexing(note))
            .count())
    }

    /// Count of all Note nodes (cheap for status output — no body load).
    pub fn count_notes(&self) -> Result<usize, StoreError> {
        // nw-648 review: an aggregate, not a fetch of every uid to count rows.
        let conn = self.conn()?;
        let mut result = conn
            .query("MATCH (n:Note) RETURN count(n)")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        match result.next() {
            Some(row) => Ok(usize::try_from(extract_i64(&row, 0)?).unwrap_or(0)),
            None => Ok(0),
        }
    }

    /// nw-648: note count for ONE vault, as an aggregate.
    pub fn count_notes_in_vault(&self, vault_uid: &str) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("MATCH (n:Note) WHERE n.vault_uid = $vid RETURN count(n)")
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![("vid", Value::String(vault_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => Ok(usize::try_from(extract_i64(&row, 0)?).unwrap_or(0)),
            None => Ok(0),
        }
    }

    /// nw-648: one uid-ordered page of notes strictly after `after`, optionally
    /// within one vault. Keyset paging: every page costs one bounded top-k, so
    /// a vault of any size pages to completion — unlike `offset`, whose scan
    /// grows with the skip and is therefore capped by its callers.
    ///
    /// The page's [`NoteKeysetPage::next_after`] is computed from the rows the
    /// scan REACHED, before corrupt ones are dropped (nw-648 review): a full
    /// scan that decoded one row short is not the end of the vault, and a
    /// caller that read "short page" as "done" lost every later note.
    pub fn list_notes_after(
        &self,
        vault_uid: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<NoteKeysetPage, StoreError> {
        if limit == 0 {
            return Ok(NoteKeysetPage::default());
        }
        let conn = self.conn()?;
        let mut clauses = Vec::new();
        let mut params = Vec::new();
        if let Some(vid) = vault_uid {
            clauses.push("n.vault_uid = $vid");
            params.push(("vid", Value::String(vid.to_string())));
        }
        if let Some(after) = after {
            clauses.push("n.uid > $after");
            params.push(("after", Value::String(after.to_string())));
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        // LIMIT is inlined (Ladybug/Kuzu does not bind it); a usize from code.
        let q = format!(
            "MATCH (n:Note){where_clause} RETURN {NOTE_COLUMNS} ORDER BY n.uid LIMIT {limit}"
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, params)
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        let mut scanned = 0usize;
        let mut last_uid: Option<String> = None;
        let rows = result.map(|row| {
            scanned += 1;
            // The raw uid, NUL check skipped: it only has to be what Cypher
            // compared in `n.uid > $after`, so the next page resumes after it
            // even when this row itself is too corrupt to return.
            if let Some(Value::String(uid)) = row.first() {
                last_uid = Some(uid.clone());
            }
            row_to_note(&row)
        });
        let (notes, _integrity) = collect_tolerating_corrupt(rows, "list_notes_after")?;
        let next_after = if scanned >= limit { last_uid } else { None };
        Ok(NoteKeysetPage { notes, next_after })
    }

    /// nw-988: one uid-ordered page of the notes carrying a tag, strictly
    /// after `after`: notes tagged directly (`NOTE_TAGGED_WITH`) plus notes
    /// with a tagged section (`SECTION_TAGGED_WITH`), each note once. An
    /// unknown tag lists nothing (the caller owns the 404).
    ///
    /// Cost: a direct read by tag, never a context expansion. Each of the two
    /// queries starts at the one `Tag` node (primary-key match), walks only
    /// that tag's incoming edges and returns at most `limit + 1` rows. The work
    /// is bounded by the number of notes carrying the tag (the tag's carriers
    /// are read and ordered on every page, so it is proportional to them, not
    /// to the page size) and never follows links, so it does not depend on
    /// what those notes link to. The page's `next_after` is the last uid
    /// returned, `None` when no note remains beyond the page (the queries fetch
    /// `limit + 1`, so an exact multiple of `limit` ends cleanly).
    pub fn list_notes_for_tag_after(
        &self,
        tag_uid: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<NoteKeysetPage, StoreError> {
        Ok(self.tagged_notes_page(tag_uid, after, limit)?.0)
    }

    /// nw-988: how many distinct notes carry the tag, directly or through a
    /// section. Reads only uids, from the same two edge walks as the page.
    pub fn count_notes_for_tag(&self, tag_uid: &str) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let mut uids: HashSet<String> = HashSet::new();
        // The section path joins to `Note`, as the page does, so a tagged
        // section whose note row is absent is not counted: the total is
        // exactly what paging can return.
        for query in [
            "MATCH (n:Note)-[:NOTE_TAGGED_WITH]->(t:Tag {uid: $tid}) RETURN n.uid",
            "MATCH (s:Section)-[:SECTION_TAGGED_WITH]->(t:Tag {uid: $tid}) \
             WITH DISTINCT s.note_uid AS carrier MATCH (n:Note {uid: carrier}) RETURN n.uid",
        ] {
            let mut stmt = conn
                .prepare(query)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let result = conn
                .execute(&mut stmt, vec![("tid", Value::String(tag_uid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            for row in result {
                uids.insert(extract_string(&row, 0)?);
            }
        }
        Ok(uids.len())
    }

    /// The page behind [`Self::list_notes_for_tag_after`], plus how many rows
    /// the two queries returned: at most `2 * (limit + 1)`, and exactly the number of
    /// carriers when the tag has at most `limit`. The count is what the
    /// cost guard asserts on, instead of a wall-clock bound.
    fn tagged_notes_page(
        &self,
        tag_uid: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(NoteKeysetPage, usize), StoreError> {
        if limit == 0 {
            return Ok((NoteKeysetPage::default(), 0));
        }
        let conn = self.conn()?;
        let mut params = vec![("tid", Value::String(tag_uid.to_string()))];
        let (note_filter, section_filter) = match after {
            Some(after) => {
                params.push(("after", Value::String(after.to_string())));
                ("WHERE n.uid > $after", "WHERE s.note_uid > $after")
            }
            None => ("", ""),
        };
        // LIMIT is inlined (Ladybug/Kuzu does not bind it); a usize from code.
        // One extra row tells a full last page from a page with more behind it.
        let fetch = limit + 1;
        let direct = format!(
            "MATCH (n:Note)-[:NOTE_TAGGED_WITH]->(t:Tag {{uid: $tid}}) {note_filter} \
             RETURN {NOTE_COLUMNS} ORDER BY n.uid LIMIT {fetch}"
        );
        // Distinct note uids first (a note with several tagged sections is
        // one carrier), joined to `Note` before the cut so a carrier with no
        // note row cannot take a slot, then cut to `limit + 1`.
        let inline = format!(
            "MATCH (s:Section)-[:SECTION_TAGGED_WITH]->(t:Tag {{uid: $tid}}) {section_filter} \
             WITH DISTINCT s.note_uid AS carrier \
             MATCH (n:Note {{uid: carrier}}) \
             RETURN {NOTE_COLUMNS} ORDER BY n.uid LIMIT {fetch}"
        );
        let mut scanned = 0usize;
        let mut reached: std::collections::BTreeMap<String, Result<Note, StoreError>> =
            std::collections::BTreeMap::new();
        for query in [direct, inline] {
            let mut stmt = conn
                .prepare(&query)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let result = conn
                .execute(&mut stmt, params.clone())
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            for row in result {
                scanned += 1;
                // The raw uid, as in `list_notes_after`: the cursor must point
                // past a row even when that row is too corrupt to return.
                if let Some(Value::String(uid)) = row.first() {
                    reached
                        .entry(uid.clone())
                        .or_insert_with(|| row_to_note(&row));
                }
            }
        }
        // Both queries are cut at `limit + 1` after the join to `Note`, so the
        // first `limit` uids of their union are exactly the page, and a
        // `limit + 1`th uid means more notes remain.
        let more = reached.len() > limit;
        let mut next_after = None;
        let mut rows = Vec::with_capacity(limit.min(reached.len()));
        for (uid, note) in reached.into_iter().take(limit) {
            next_after = Some(uid);
            rows.push(note);
        }
        let (notes, _integrity) =
            collect_tolerating_corrupt(rows.into_iter(), "list_notes_for_tag")?;
        Ok((
            NoteKeysetPage {
                notes,
                next_after: if more { next_after } else { None },
            },
            scanned,
        ))
    }

    /// nw-648: note count per vault uid, in one aggregate query. The web
    /// explorer used to count the rows of one 1000-note page per vault, so a
    /// second vault (or anything past the page) was simply absent. A vault
    /// with no notes has no entry.
    pub fn note_counts_by_vault(
        &self,
    ) -> Result<std::collections::HashMap<String, usize>, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (n:Note) RETURN n.vault_uid, count(n)")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut counts = std::collections::HashMap::new();
        for row in result {
            let count = usize::try_from(extract_i64(&row, 1)?).unwrap_or(0);
            counts.insert(extract_string(&row, 0)?, count);
        }
        Ok(counts)
    }

    /// Count note structure without hydrating section text.
    pub fn note_structure_counts(&self, note_uid: &str) -> Result<(usize, usize), StoreError> {
        let conn = self.conn()?;
        let mut counts = Vec::new();
        for (table, alias) in [("Heading", "h"), ("Section", "s")] {
            let mut stmt = conn
                .prepare(&format!(
                    "MATCH ({alias}:{table}) WHERE {alias}.note_uid = $nid RETURN count({alias})"
                ))
                .map_err(|e| StoreError::Query(e.to_string()))?;
            let mut result = conn
                .execute(&mut stmt, vec![("nid", Value::String(note_uid.to_owned()))])
                .map_err(|e| StoreError::Query(e.to_string()))?;
            counts.push(match result.next() {
                Some(row) => usize::try_from(extract_i64(&row, 0)?).unwrap_or(0),
                None => 0,
            });
        }
        Ok((counts[0], counts[1]))
    }
    /// A bounded document-order outline; no section bodies are loaded.
    pub fn headings_in_note_bounded(
        &self,
        note_uid: &str,
        limit: usize,
    ) -> Result<Vec<Heading>, StoreError> {
        let conn = self.conn()?;
        let cols = HEADING_COLUMNS
            .replace("h.text", "substring(h.text,1,256)")
            .replace("h.slug", "substring(h.slug,1,256)");
        let mut stmt = conn.prepare(&format!("MATCH (h:Heading) WHERE h.note_uid = $nid RETURN {cols} ORDER BY h.start_line,h.uid LIMIT {limit}")).map_err(|e| StoreError::Query(e.to_string()))?;
        let result = conn
            .execute(&mut stmt, vec![("nid", Value::String(note_uid.to_owned()))])
            .map_err(|e| StoreError::Query(e.to_string()))?;
        result.map(|row| row_to_heading(&row)).collect()
    }
    /// Selection happens against complete heading text before the bounded
    /// prefix is hydrated, so later or long headings remain addressable.
    pub fn selected_headings_bounded(
        &self,
        note_uid: &str,
        names: &[String],
        limit: usize,
    ) -> Result<Vec<Heading>, StoreError> {
        let conn = self.conn()?;
        let cols = HEADING_COLUMNS
            .replace("h.text", "substring(h.text,1,256)")
            .replace("h.slug", "substring(h.slug,1,256)");
        let mut stmt = conn.prepare(&format!("MATCH (h:Heading) WHERE h.note_uid=$nid AND lower(h.text) IN $names RETURN {cols} ORDER BY h.start_line,h.uid LIMIT {limit}")).map_err(|e| StoreError::Query(e.to_string()))?;
        let names = Value::List(
            lbug::LogicalType::String,
            names
                .iter()
                .map(|name| Value::String(name.to_lowercase()))
                .collect(),
        );
        conn.execute(
            &mut stmt,
            vec![
                ("nid", Value::String(note_uid.to_owned())),
                ("names", names),
            ],
        )
        .map_err(|e| StoreError::Query(e.to_string()))?
        .map(|row| row_to_heading(&row))
        .collect()
    }

    /// Bounded Unicode-character window over one indexed heading. Metadata
    /// previews may truncate heading text; selected body rendering must not.
    pub fn heading_text_window(
        &self,
        heading_uid: &str,
        offset: u64,
        limit: usize,
    ) -> Result<(Option<String>, u64, String), StoreError> {
        let start = offset
            .checked_add(1)
            .ok_or_else(|| StoreError::Query("heading offset overflow".into()))?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!("MATCH (h:Heading) WHERE h.uid=$hid RETURN substring(h.text,{start},{limit}),size(h.text),h.content_hash LIMIT 1")).map_err(|e|StoreError::Query(e.to_string()))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![("hid", Value::String(heading_uid.to_owned()))],
            )
            .map_err(|e| StoreError::Query(e.to_string()))?;
        match result.next() {
            Some(row) => Ok((
                Some(extract_string(&row, 0)?),
                extract_i64(&row, 1)? as u64,
                extract_string(&row, 2)?,
            )),
            None => Ok((None, 0, String::new())),
        }
    }

    /// Bounded Unicode-character window over one indexed section. The exact
    /// source character count permits continuation without hydrating its tail.
    pub fn section_text_window(
        &self,
        heading_uid: &str,
        offset: u64,
        limit: usize,
    ) -> Result<(Option<String>, u64, String), StoreError> {
        let start = offset
            .checked_add(1)
            .ok_or_else(|| StoreError::Query("section offset overflow".into()))?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!("MATCH (s:Section) WHERE s.heading_uid=$hid RETURN substring(s.text_content,{start},{limit}),size(s.text_content),s.text_hash ORDER BY s.start_line,s.uid LIMIT 1")).map_err(|e|StoreError::Query(e.to_string()))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![("hid", Value::String(heading_uid.to_owned()))],
            )
            .map_err(|e| StoreError::Query(e.to_string()))?;
        match result.next() {
            Some(row) => Ok((
                Some(extract_string(&row, 0)?),
                extract_i64(&row, 1)? as u64,
                extract_string(&row, 2)?,
            )),
            None => Ok((None, 0, String::new())),
        }
    }

    /// Fetch just one selected section with a bounded text prefix.
    pub fn section_for_heading_bounded(
        &self,
        heading_uid: &str,
        bytes: usize,
    ) -> Result<Option<Section>, StoreError> {
        let conn = self.conn()?;
        let cols = SECTION_COLUMNS.replace(
            "s.text_content",
            &format!("substring(s.text_content,1,{bytes})"),
        );
        let mut stmt = conn.prepare(&format!("MATCH (s:Section) WHERE s.heading_uid = $hid RETURN {cols} ORDER BY s.start_line,s.uid LIMIT 1")).map_err(|e| StoreError::Query(e.to_string()))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![("hid", Value::String(heading_uid.to_owned()))],
            )
            .map_err(|e| StoreError::Query(e.to_string()))?;
        result.next().map(|row| row_to_section(&row)).transpose()
    }
    /// Strict lightweight lookup population. Ambiguity previews never hydrate
    /// frontmatter/raw YAML for every matching note.
    pub fn note_lookup_metadata(&self) -> Result<Vec<Note>, StoreError> {
        self.note_lookup_metadata_matching(None)
    }
    pub fn note_lookup_metadata_by_title(&self, title: &str) -> Result<Vec<Note>, StoreError> {
        self.note_lookup_metadata_matching(Some(title))
    }
    fn note_lookup_metadata_matching(&self, title: Option<&str>) -> Result<Vec<Note>, StoreError> {
        let conn = self.conn()?;
        let cols = NOTE_COLUMNS
            .replace("n.frontmatter_raw", "''")
            .replace("n.frontmatter", "''");
        let predicate = if title.is_some() {
            " WHERE lower(n.title)=$title"
        } else {
            ""
        };
        let mut stmt = conn
            .prepare(&format!(
                "MATCH (n:Note){predicate} RETURN {cols} ORDER BY n.file_path,n.uid"
            ))
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let params = title
            .map(|title| vec![("title", Value::String(title.to_lowercase()))])
            .unwrap_or_default();
        let result = conn
            .execute(&mut stmt, params)
            .map_err(|e| StoreError::Query(e.to_string()))?;
        result.map(|row| row_to_note(&row)).collect()
    }

    /// Return all headings in a given note, in document order (by start_line).
    pub fn headings_in_note(&self, note_uid: &str) -> Result<Vec<Heading>, StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (h:Heading) WHERE h.note_uid = $nid RETURN {HEADING_COLUMNS}");
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("nid", Value::String(note_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        let mut headings: Vec<Heading> = result
            .map(|row| row_to_heading(&row))
            .collect::<Result<_, _>>()?;
        headings.sort_by_key(|h| h.start_line);
        Ok(headings)
    }

    /// Return all sections in a given note, in document order (by start_line).
    pub fn sections_in_note(&self, note_uid: &str) -> Result<Vec<Section>, StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (s:Section) WHERE s.note_uid = $nid RETURN {SECTION_COLUMNS}");
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("nid", Value::String(note_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        let mut sections: Vec<Section> = result
            .map(|row| row_to_section(&row))
            .collect::<Result<_, _>>()?;
        sections.sort_by_key(|s| s.start_line);
        Ok(sections)
    }

    /// Batch primary-key-oriented section hydration for derived-index hits.
    pub fn lookup_sections_by_uids(&self, uids: &[String]) -> Result<Vec<Section>, StoreError> {
        // nw-141: primary-key probes via UNWIND, not a disjunction of equality
        // predicates. An OR chain is a single non-EQUALS predicate to the
        // planner, so it is never rewritten into a PRIMARY_KEY_SCAN and each
        // chunk degenerates to a full table scan. See lookup_symbols_by_uids.
        const CHUNK: usize = 256;
        let conn = self.conn()?;
        let mut sections = Vec::with_capacity(uids.len());
        for chunk in uids.chunks(CHUNK) {
            if chunk.is_empty() {
                continue;
            }
            let in_list: String = chunk
                .iter()
                .map(|u| format!("'{}'", u.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "UNWIND [{}] AS want_uid \
                 MATCH (s:Section {{uid: want_uid}}) RETURN {}",
                in_list, SECTION_COLUMNS
            );
            let rows = conn
                .query(&query)
                .map_err(|error| StoreError::Query(format!("section UID batch: {error}")))?;
            sections.extend(
                rows.map(|row| row_to_section(&row))
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        Ok(sections)
    }

    /// Heading rows for `uids`, skipping corrupt rows the same way a full scan does.
    pub fn lookup_headings_by_uids_with_integrity(
        &self,
        uids: &[String],
    ) -> Result<(Vec<Heading>, ScanIntegrity), StoreError> {
        const CHUNK: usize = 256;
        let conn = self.conn()?;
        let mut headings = Vec::with_capacity(uids.len());
        let mut integrity = ScanIntegrity::default();
        for chunk in uids.chunks(CHUNK) {
            if chunk.is_empty() {
                continue;
            }
            let in_list: String = chunk
                .iter()
                .map(|uid| format!("'{}'", uid.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "UNWIND [{}] AS want_uid \
                 MATCH (h:Heading {{uid: want_uid}}) RETURN {}",
                in_list, HEADING_COLUMNS
            );
            let rows = conn
                .query(&query)
                .map_err(|error| StoreError::Query(format!("heading UID batch: {error}")))?;
            let (found, chunk_integrity) = collect_tolerating_corrupt(
                rows.map(|row| row_to_heading(&row)),
                "lookup_headings",
            )?;
            integrity.returned += chunk_integrity.returned;
            integrity.skipped_corrupt += chunk_integrity.skipped_corrupt;
            if integrity.first_reason.is_none() {
                integrity.first_reason = chunk_integrity.first_reason;
            }
            headings.extend(found);
        }
        Ok((headings, integrity))
    }

    /// List all Heading nodes across all vaults/notes.
    /// Used by the brain_search substring fallback to extend title-only search
    /// to heading text.
    ///
    /// Corrupt rows are skipped (nw-335); see
    /// [`Self::list_all_headings_with_integrity`] for callers that claim
    /// completeness.
    pub fn list_all_headings(&self) -> Result<Vec<Heading>, StoreError> {
        Ok(self.list_all_headings_with_integrity()?.0)
    }

    /// [`Self::list_all_headings`] plus what the scan actually covered.
    pub fn list_all_headings_with_integrity(
        &self,
    ) -> Result<(Vec<Heading>, ScanIntegrity), StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (h:Heading) RETURN {HEADING_COLUMNS}");
        let result = conn
            .query(&q)
            .map_err(|e| StoreError::Query(e.to_string()))?;
        collect_tolerating_corrupt(result.map(|row| row_to_heading(&row)), "list_all_headings")
    }

    /// List all Section nodes across all vaults/notes (includes `text_content`).
    /// Used by the brain_search substring fallback to search section bodies.
    ///
    /// Corrupt rows are skipped (nw-335); see
    /// [`Self::list_all_sections_with_integrity`] for callers that claim
    /// completeness.
    pub fn list_all_sections(&self) -> Result<Vec<Section>, StoreError> {
        Ok(self.list_all_sections_with_integrity()?.0)
    }

    /// [`Self::list_all_sections`] plus what the scan actually covered.
    pub fn list_all_sections_with_integrity(
        &self,
    ) -> Result<(Vec<Section>, ScanIntegrity), StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (s:Section) RETURN {SECTION_COLUMNS}");
        let result = conn
            .query(&q)
            .map_err(|e| StoreError::Query(e.to_string()))?;
        collect_tolerating_corrupt(result.map(|row| row_to_section(&row)), "list_all_sections")
    }

    /// List all Heading nodes belonging to notes in the given vault.
    pub fn list_headings_by_vault(&self, vault_uid: &str) -> Result<Vec<Heading>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (n:Note {{vault_uid: $vid}})-[:NOTE_HAS_HEADING]->(h:Heading) RETURN {HEADING_COLUMNS}"
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("vid", Value::String(vault_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_heading(&row)).collect()
    }

    /// List all Section nodes belonging to notes in the given vault.
    pub fn list_sections_by_vault(&self, vault_uid: &str) -> Result<Vec<Section>, StoreError> {
        let conn = self.conn()?;
        let q = format!(
            "MATCH (n:Note {{vault_uid: $vid}})-[:NOTE_HAS_SECTION]->(s:Section) RETURN {SECTION_COLUMNS}"
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("vid", Value::String(vault_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_section(&row)).collect()
    }

    /// Count of all Heading nodes — cheap status check.
    pub fn count_headings(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (h:Heading) RETURN h.uid")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        Ok(result.count())
    }

    /// Count of all Section nodes — cheap status check.
    pub fn count_sections(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (s:Section) RETURN s.uid")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        Ok(result.count())
    }

    /// List all Tag nodes, optionally filtered by vault UID.
    pub fn list_tags(&self, vault_uid: Option<&str>) -> Result<Vec<Tag>, StoreError> {
        let conn = self.conn()?;
        let cols = "t.uid, t.vault_uid, t.name";
        let result = if let Some(vid) = vault_uid {
            let q = format!("MATCH (t:Tag) WHERE t.vault_uid = $vid RETURN {cols}");
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            conn.execute(&mut stmt, vec![("vid", Value::String(vid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?
        } else {
            let q = format!("MATCH (t:Tag) RETURN {cols}");
            conn.query(&q)
                .map_err(|e| StoreError::Query(e.to_string()))?
        };
        result
            .map(|row| {
                Ok(Tag {
                    uid: extract_string(&row, 0)?,
                    vault_uid: extract_string(&row, 1)?,
                    name: extract_string(&row, 2)?,
                })
            })
            .collect()
    }

    /// Look up a single Tag by UID.
    pub fn lookup_tag(&self, uid: &str) -> Result<Tag, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (t:Tag {uid: $uid}) RETURN t.uid, t.vault_uid, t.name";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => Ok(Tag {
                uid: extract_string(&row, 0)?,
                vault_uid: extract_string(&row, 1)?,
                name: extract_string(&row, 2)?,
            }),
            None => Err(StoreError::NotFound),
        }
    }

    /// Count of all Tag nodes.
    pub fn count_tags(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (t:Tag) RETURN t.uid")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        Ok(result.count())
    }

    /// Total count of Symbol nodes in the graph.
    pub fn count_symbols(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (s:Symbol) RETURN s.uid")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        Ok(result.count())
    }

    /// Return the UIDs of every Symbol currently attached to the given files.
    ///
    /// Liveness scoped to exactly the files a run touched, for targeted
    /// embedding reconciliation. Deliberately NOT repo-scoped: the code
    /// watcher runs this on every save, and a repo-wide symbol scan on a large
    /// repo would put a six-figure row count in the path of every keystroke-
    /// triggered re-index. One query per touched file mirrors what
    /// `delete_symbols_in_file_on` already pays, so the added cost is a
    /// constant factor on work the run does anyway.
    ///
    /// Sound because the file set is exactly the set the caller deleted from:
    /// a UID can only reappear in a file the run wrote, and the rename path
    /// touches both the source and destination paths.
    /// The Note and Heading UIDs owned by `note_uid` that currently carry an
    /// embedding candidate — collected BEFORE a cascade delete so the caller
    /// can tombstone whatever does not come back.
    ///
    /// Mirrors `delete_note_cascade_on`'s own two passes: ownership by the
    /// `note_uid` PROPERTY and by the `NOTE_HAS_SECTION`/`NOTE_HAS_HEADING`
    /// EDGE. The cascade runs both because the edge is not guaranteed, so
    /// collecting by only one of them would miss exactly the fragments the
    /// cascade exists to catch.
    pub fn note_embedding_candidate_uids(&self, note_uid: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        // Same `\'` escaping as `symbol_uids_for_files`: these queries and the
        // cascade's must select the SAME rows for the liveness difference to
        // be sound.
        let safe = note_uid.replace('\'', "\\'");
        let mut uids = vec![note_uid.to_string()];
        for query in [
            format!("MATCH (h:Heading) WHERE h.note_uid = '{safe}' RETURN h.uid"),
            format!(
                "MATCH (n:Note {{uid: '{safe}'}})-[:NOTE_HAS_HEADING]->(h:Heading) RETURN h.uid"
            ),
        ] {
            let Ok(mut stmt) = conn.prepare(&query) else {
                // A schema without that edge type is not an error here; the
                // property pass still covers ownership.
                continue;
            };
            let rows = conn
                .execute(&mut stmt, vec![])
                .map_err(|e| StoreError::Query(format!("note embedding candidates: {e}")))?;
            for row in rows {
                if let Some(Value::String(uid)) = row.first() {
                    uids.push(uid.clone());
                }
            }
        }
        uids.sort();
        uids.dedup();
        Ok(uids)
    }

    /// Which of `candidates` still exist as a Note or Heading.
    pub fn live_vault_node_uids(
        &self,
        candidates: &[String],
    ) -> Result<HashSet<String>, StoreError> {
        let mut live = HashSet::new();
        if candidates.is_empty() {
            return Ok(live);
        }
        let conn = self.conn()?;
        for candidate in candidates {
            let safe = candidate.replace('\'', "\\'");
            for label in ["Note", "Heading"] {
                let query =
                    format!("MATCH (n:{label}) WHERE n.uid = '{safe}' RETURN n.uid LIMIT 1");
                let Ok(mut stmt) = conn.prepare(&query) else {
                    continue;
                };
                let rows = conn
                    .execute(&mut stmt, vec![])
                    .map_err(|e| StoreError::Query(format!("live vault nodes: {e}")))?;
                if rows.into_iter().next().is_some() {
                    live.insert(candidate.clone());
                    break;
                }
            }
        }
        Ok(live)
    }

    /// Read symbol identities for these files in one repository.
    pub fn symbol_uids_for_files(
        &self,
        repo_uid: &str,
        file_paths: &[String],
    ) -> Result<HashSet<String>, StoreError> {
        if file_paths.is_empty() {
            return Ok(HashSet::new());
        }
        let conn = self.conn()?;
        let paths: Vec<_> = file_paths.iter().map(String::as_str).collect();
        Self::symbol_uids_for_files_on(&conn, repo_uid, &paths)
    }

    /// Read through the caller's connection so a replacement and its
    /// post-commit embedding check use the same repo and file predicates.
    pub(crate) fn symbol_uids_for_files_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
        file_paths: &[&str],
    ) -> Result<HashSet<String>, StoreError> {
        const FILES_PER_QUERY: usize = 1024;
        let mut uids = HashSet::new();
        if file_paths.is_empty() {
            return Ok(uids);
        }
        let mut statement = conn
            .prepare(
                "MATCH (s:Symbol) WHERE s.repo_uid = $repo AND s.file_path IN $paths RETURN s.uid",
            )
            .map_err(|e| StoreError::Query(format!("prepare symbol UID batch: {e}")))?;
        for batch in file_paths.chunks(FILES_PER_QUERY) {
            let rows = conn
                .execute(
                    &mut statement,
                    vec![
                        ("repo", repo_uid.into()),
                        ("paths", crate::write::string_list(batch)),
                    ],
                )
                .map_err(|e| StoreError::Query(format!("list symbol UIDs for file batch: {e}")))?;
            for row in rows {
                uids.insert(extract_string(&row, 0)?);
            }
        }
        Ok(uids)
    }

    /// Return the authoritative set of graph-node UIDs supported by the
    /// sidecar embedding index. The embedding producers currently cover
    /// Symbols, Notes, and Headings; querying all three protects vault data
    /// while code-repo deletion reconciles Symbol vectors.
    pub(crate) fn live_embedding_node_uids(&self) -> Result<HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let mut uids = HashSet::new();
        for query in [
            "MATCH (s:Symbol) RETURN s.uid",
            "MATCH (n:Note) RETURN n.uid",
            "MATCH (h:Heading) RETURN h.uid",
        ] {
            let result = conn
                .query(query)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            for row in result {
                uids.insert(extract_string(&row, 0)?);
            }
        }
        Ok(uids)
    }

    /// Return every UID-bearing graph node currently present. This is the
    /// authoritative liveness set for UID-keyed external sidecars.
    pub fn live_graph_node_uids(&self) -> Result<HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let mut uids = HashSet::new();
        for query in [
            "MATCH (n:Repo) RETURN n.uid",
            "MATCH (n:File) RETURN n.uid",
            "MATCH (n:Service) RETURN n.uid",
            "MATCH (n:Symbol) RETURN n.uid",
            "MATCH (n:Vault) RETURN n.uid",
            "MATCH (n:Note) RETURN n.uid",
            "MATCH (n:Heading) RETURN n.uid",
            "MATCH (n:Section) RETURN n.uid",
            "MATCH (n:Tag) RETURN n.uid",
            "MATCH (n:Project) RETURN n.uid",
            "MATCH (n:Contract) RETURN n.uid",
            "MATCH (n:UnresolvedWikilink) RETURN n.uid",
        ] {
            let result = conn.query(query).map_err(|error| {
                StoreError::Query(format!(
                    "graph UID liveness query failed ({query}): {error}"
                ))
            })?;
            for row in result {
                uids.insert(extract_string(&row, 0)?);
            }
        }
        Ok(uids)
    }

    /// Count symbols grouped by their owning repo (`repo_uid` -> count).
    /// Used by backup manifests to report per-repo symbol totals without
    /// loading full symbol rows.
    pub fn count_symbols_by_repo(
        &self,
    ) -> Result<std::collections::HashMap<String, usize>, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (s:Symbol) RETURN s.repo_uid, count(s.uid)")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut counts = std::collections::HashMap::new();
        for row in result {
            let repo_uid = extract_string(&row, 0)?;
            let count = extract_i64(&row, 1).unwrap_or(0).max(0) as usize;
            counts.insert(repo_uid, count);
        }
        Ok(counts)
    }

    /// Returns true when the repo has any indexed content — an existence
    /// probe (`LIMIT 1`) used to detect repos whose indexed SHA was committed
    /// but whose content never landed (interrupted index).
    ///
    /// Two legs, matching what each index path writes:
    /// - Code index: `File` nodes keyed by `repo_uid` are written for EVERY
    ///   parsed file regardless of symbol count (`index.rs`), so a healthy
    ///   code repo — even one whose files yield zero symbols — always has
    ///   File rows; a crash before content landed has none.
    /// - Server-mode vault index: writes only Note/Section/Heading nodes
    ///   (linked `Vault -[:VAULT_HAS_NOTE]-> Note`; notes carry `vault_uid`,
    ///   no `repo_uid`) and records the SHA on a Repo row whose `url` equals
    ///   the Vault's `name` — both are the job's repo URL (`vault_name` in
    ///   `index_md.rs`). The name is matched with and without a trailing
    ///   slash: the Repo row stores the trimmed URL while `Vault.name` keeps
    ///   it verbatim.
    pub fn repo_has_content(&self, repo: &Repo) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        // Leg 1: code content.
        let mut stmt = conn
            .prepare("MATCH (f:File) WHERE f.repo_uid = $repo RETURN f.uid LIMIT 1")
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("repo", Value::String(repo.uid.clone()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        if result.next().is_some() {
            return Ok(true);
        }
        // Leg 2: vault content (server-mode vault Repo rows).
        let trimmed = repo.url.trim_end_matches('/');
        let mut stmt = conn
            .prepare(
                "MATCH (v:Vault)-[:VAULT_HAS_NOTE]->(n:Note) \
                 WHERE v.instance_id = $inst AND (v.name = $url OR v.name = $url_slash) \
                 RETURN n.uid LIMIT 1",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![
                    ("inst", Value::String(repo.instance_id.clone())),
                    ("url", Value::String(trimmed.to_string())),
                    ("url_slash", Value::String(format!("{trimmed}/"))),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        Ok(result.next().is_some())
    }

    /// True when the repo's indexed SHA was committed but no content ever
    /// landed (interrupted index) — the state the incremental self-heal and
    /// stale-check must flag. Shared so both stale-check call sites cannot
    /// drift on the predicate; errors propagate (a CI gate that cannot
    /// answer must fail, not silently pass).
    ///
    /// nw-523: a successful index of a repo with nothing eligible still records
    /// SHA plus the reader eligibility policy. That is not an interrupted write;
    /// see [`Self::repo_index_empty_complete`].
    pub fn repo_index_incomplete(&self, repo: &Repo) -> Result<bool, StoreError> {
        if self.repo_publication_incomplete(&repo.uid)? {
            return Ok(true);
        }
        Ok(!repo.indexed_sha.is_empty()
            && !self.repo_has_content(repo)?
            && self.get_repo_index_policy(&repo.uid)?.is_none())
    }

    /// True when a publication of `repo_uid` started and never reached its
    /// last write (the process died between its store transactions), so the
    /// committed graph may be partial whatever its SHA says. See
    /// [`crate::write::REPO_PUBLICATION_INCOMPLETE_PREFIX`].
    pub fn repo_publication_incomplete(&self, repo_uid: &str) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $k}) RETURN count(m)")
            .map_err(|error| {
                StoreError::Query(format!("prepare publication-incomplete debt: {error}"))
            })?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![(
                    "k",
                    Value::String(format!(
                        "{}{repo_uid}",
                        crate::write::REPO_PUBLICATION_INCOMPLETE_PREFIX
                    )),
                )],
            )
            .map_err(|error| {
                StoreError::Query(format!("read publication-incomplete debt: {error}"))
            })?;
        Ok(rows
            .next()
            .and_then(|row| extract_i64(&row, 0).ok())
            .is_some_and(|count| count > 0))
    }

    /// Repo uids carrying publication-incomplete debt, sorted. Rows left by a
    /// repo that has since been removed are ignored.
    pub fn list_publication_incomplete_repos(&self) -> Result<Vec<String>, StoreError> {
        let known: std::collections::HashSet<String> = self
            .list_repos(None)?
            .into_iter()
            .map(|repo| repo.uid)
            .collect();
        let conn = self.conn()?;
        let rows = conn
            .query("MATCH (m:Meta) RETURN m.key")
            .map_err(|error| StoreError::Query(format!("list Meta keys: {error}")))?;
        let mut out: Vec<String> = rows
            .filter_map(|row| extract_string(&row, 0).ok())
            .filter_map(|key| {
                key.strip_prefix(crate::write::REPO_PUBLICATION_INCOMPLETE_PREFIX)
                    .map(str::to_string)
            })
            .filter(|uid| known.contains(uid))
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// True when an index finished (SHA and eligibility policy are present)
    /// and zero File/Note nodes landed because nothing was eligible.
    /// Distinct from [`Self::repo_index_incomplete`]: this must not set
    /// `needs_reindex` (nw-523).
    pub fn repo_index_empty_complete(&self, repo: &Repo) -> Result<bool, StoreError> {
        Ok(!repo.indexed_sha.is_empty()
            && !self.repo_has_content(repo)?
            && self.get_repo_index_policy(&repo.uid)?.is_some())
    }

    /// Returns the dimension of stored embeddings, or 0 if none exist.
    ///
    /// Checks the sidecar `EmbeddingIndex` (the authoritative source since
    /// lbug has no float-array columns). Returns 0 when the index is empty.
    pub fn embedding_dimension(&self) -> Result<u32, StoreError> {
        if let Some(dim) = self.embedding_index_dimension() {
            return Ok(u32::try_from(dim).unwrap_or(0));
        }
        Ok(0)
    }

    /// All symbols with full details including the embedding field.
    /// Used by vector KNN search to load embeddings for cosine similarity.
    ///
    /// Corrupt rows are skipped (nw-335). `dead_code` and `affected_tests` —
    /// the two callers that respectively state "N of M symbols unreachable" and
    /// decide which tests may be skipped — take
    /// [`Self::list_all_symbols_with_integrity`], because neither claim is
    /// truthful over a corpus that silently lost rows.
    pub fn list_all_symbols(&self) -> Result<Vec<nestweaver_schema::Symbol>, StoreError> {
        Ok(self.list_all_symbols_with_integrity()?.0)
    }

    /// Symbols an embedding pass should embed: every symbol except the
    /// per-file `<module>` owners (nw-113), whose embed text would be only
    /// `Module <module>` and carry no meaning.
    pub fn list_embeddable_symbols(&self) -> Result<Vec<nestweaver_schema::Symbol>, StoreError> {
        let mut symbols = self.list_all_symbols()?;
        symbols.retain(|symbol| !symbol.is_module_owner());
        Ok(symbols)
    }

    /// [`Self::list_all_symbols`] plus what the scan actually covered.
    pub fn list_all_symbols_with_integrity(
        &self,
    ) -> Result<(Vec<nestweaver_schema::Symbol>, ScanIntegrity), StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (s:Symbol) RETURN {}", SYMBOL_COLUMNS);
        let result = conn
            .query(&q)
            .map_err(|e| StoreError::Query(e.to_string()))?;
        collect_tolerating_corrupt(result.map(|row| row_to_symbol(&row)), "list_all_symbols")
    }

    /// All symbols' (uid, name, kind_string). Lightweight — no signature
    /// or file_path loaded. Used by cross-domain link discovery to scan
    /// note bodies for symbol-name matches.
    pub fn list_all_symbols_lite(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        let conn = self.conn()?;
        let result = conn
            .query("MATCH (s:Symbol) RETURN s.uid, s.name, s.kind")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut rows = Vec::new();
        for row in result {
            let uid = extract_string(&row, 0)?;
            let name = extract_string(&row, 1)?;
            let kind = extract_string(&row, 2)?;
            rows.push((uid, name, kind));
        }
        Ok(rows)
    }

    /// Every symbol's `(uid, name, kind, repo_uid, file_path)`: what
    /// note→code link resolution needs (nw-670) — the kind gates plain names,
    /// the file tells a test definition from a real one and counts defining
    /// files for the ambiguity cap, the repo decides project scope.
    #[allow(clippy::type_complexity)]
    pub fn list_symbols_for_linking(
        &self,
    ) -> Result<Vec<(String, String, String, String, String)>, StoreError> {
        let conn = self.conn()?;
        let rows = conn
            .query("MATCH (s:Symbol) RETURN s.uid, s.name, s.kind, s.repo_uid, s.file_path")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push((
                extract_string(&row, 0)?,
                extract_string(&row, 1)?,
                extract_string(&row, 2)?,
                extract_string(&row, 3)?,
                extract_string(&row, 4)?,
            ));
        }
        Ok(out)
    }

    /// Project membership as note→code link resolution scopes it (nw-670
    /// R5): every `(note_uid, project_uid)` from `PROJECT_INCLUDES_NOTE`, and
    /// every distinct `(project_uid, repo_uid)` a project's
    /// `PROJECT_INCLUDES_SYMBOL` edges reach.
    #[allow(clippy::type_complexity)]
    pub fn project_link_scopes(
        &self,
    ) -> Result<(Vec<(String, String)>, Vec<(String, String)>), StoreError> {
        let conn = self.conn()?;
        let pairs = |query: &str| -> Result<Vec<(String, String)>, StoreError> {
            let rows = conn
                .query(query)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push((extract_string(&row, 0)?, extract_string(&row, 1)?));
            }
            Ok(out)
        };
        let notes =
            pairs("MATCH (p:Project)-[:PROJECT_INCLUDES_NOTE]->(n:Note) RETURN n.uid, p.uid")?;
        // nw-678: member repos (durable), plus the repos any surviving legacy
        // per-symbol edges reach, for a graph not yet re-materialized. A
        // database this binary never opened writable has no repo table yet
        // (nw-670 re-review N3): no durable membership, not an error.
        let mut repos = tolerate_missing_table(pairs(
            "MATCH (p:Project)-[:PROJECT_INCLUDES_REPO]->(r:Repo) RETURN p.uid, r.uid",
        ))?;
        repos.extend(pairs(
            "MATCH (p:Project)-[:PROJECT_INCLUDES_SYMBOL]->(s:Symbol) \
             RETURN DISTINCT p.uid, s.repo_uid",
        )?);
        repos.sort();
        repos.dedup();
        Ok((notes, repos))
    }

    /// Whether any REFERENCES_CODE edge exists — an O(1) probe (the rules
    /// migration skips its purge publication on a graph with none).
    pub fn has_references_code_edges(&self) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        for query in [
            "MATCH ()-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->() RETURN 1 LIMIT 1",
            "MATCH ()-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->() RETURN 1 LIMIT 1",
        ] {
            let found = conn
                .query(query)
                .map(|mut rows| rows.next().is_some())
                .map_err(|e| StoreError::Query(e.to_string()));
            if tolerate_missing_table(found)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Total count of REFERENCES_CODE edges (note-to-symbol + section-to-symbol).
    /// Useful for status output to confirm cross-domain discovery happened.
    pub fn count_references_code_edges(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let note_to_sym = conn
            .query("MATCH ()-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->() RETURN r")
            .map_err(|e| StoreError::Query(e.to_string()))?
            .count();
        let sec_to_sym = conn
            .query("MATCH ()-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->() RETURN r")
            .map_err(|e| StoreError::Query(e.to_string()))?
            .count();
        Ok(note_to_sym + sec_to_sym)
    }

    /// Every REFERENCES_CODE edge as `(from_uid, symbol_uid, confidence,
    /// source)`, note-to-symbol and section-to-symbol together, sorted. The
    /// two relations never share a `from_uid` (a Note uid is not a Section
    /// uid), so the union is unambiguous. nw-668: lets a caller compare the
    /// EXACT edge set two discovery paths produce, not just a count.
    pub fn list_references_code_edges(
        &self,
    ) -> Result<Vec<(String, String, f64, String)>, StoreError> {
        let conn = self.conn()?;
        let mut out = Vec::new();
        for query in [
            "MATCH (a:Note)-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->(b:Symbol) \
             RETURN a.uid, b.uid, r.confidence, r.source",
            "MATCH (a:Section)-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->(b:Symbol) \
             RETURN a.uid, b.uid, r.confidence, r.source",
        ] {
            let rows = conn
                .query(query)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            for row in rows {
                let confidence = match row.get(2) {
                    Some(lbug::Value::Float(value)) => f64::from(*value),
                    Some(lbug::Value::Double(value)) => *value,
                    _ => f64::NAN,
                };
                out.push((
                    extract_string(&row, 0)?,
                    extract_string(&row, 1)?,
                    confidence,
                    extract_string(&row, 3)?,
                ));
            }
        }
        out.sort_by(|a, b| {
            (&a.0, &a.1, &a.3)
                .cmp(&(&b.0, &b.1, &b.3))
                .then(a.2.total_cmp(&b.2))
        });
        Ok(out)
    }

    /// The REFERENCES_CODE edges of the notes in `note_uids` — each note's own
    /// and its sections' — as `(note_uid, from_uid, symbol_uid, confidence)`.
    /// `from_uid` is the note itself or one of its sections.
    ///
    /// nw-675: the code-link reconciler compares these with the edges the
    /// notes SHOULD have, one bounded chunk of notes at a time, and rewrites
    /// only the notes that differ. Reading every edge in the graph at once is
    /// what this avoids.
    pub fn references_code_edges_for_notes(
        &self,
        note_uids: &[String],
    ) -> Result<Vec<(String, String, String, f64)>, StoreError> {
        let conn = self.conn()?;
        let mut out = Vec::new();
        for note_uid in note_uids {
            for (from, to, confidence, _) in Self::cross_domain_edges_for_note_on(&conn, note_uid)?
            {
                out.push((note_uid.clone(), from, to, f64::from(confidence)));
            }
        }
        Ok(out)
    }

    /// The REFERENCES_CODE edges leaving each Note or Section in `from_uids`
    /// themselves (not a note's sections), as `(from_uid, symbol_uid,
    /// confidence)`. nw-670 re-review F2: a note seed's directly linked code.
    pub fn references_code_edges_from(
        &self,
        from_uids: &[String],
    ) -> Result<Vec<(String, String, f64)>, StoreError> {
        let conn = self.conn()?;
        let mut out = Vec::new();
        for chunk in from_uids.chunks(256) {
            let uids = Value::List(
                lbug::LogicalType::String,
                chunk.iter().map(|uid| Value::String(uid.clone())).collect(),
            );
            for query in [
                "UNWIND $uids AS u \
                 MATCH (a:Note {uid: u})-[r:REFERENCES_CODE_NOTE_TO_SYMBOL]->(b:Symbol) \
                 RETURN a.uid, b.uid, r.confidence",
                "UNWIND $uids AS u \
                 MATCH (a:Section {uid: u})-[r:REFERENCES_CODE_SECTION_TO_SYMBOL]->(b:Symbol) \
                 RETURN a.uid, b.uid, r.confidence",
            ] {
                let mut stmt = conn
                    .prepare(query)
                    .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
                let rows = conn
                    .execute(&mut stmt, vec![("uids", uids.clone())])
                    .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
                for row in rows {
                    out.push((
                        extract_string(&row, 0)?,
                        extract_string(&row, 1)?,
                        extract_f64(&row, 2)?,
                    ));
                }
            }
        }
        Ok(out)
    }

    /// How many symbols the repos in `repo_uids` hold (nw-678: a project's
    /// derived member-symbol count).
    pub fn count_symbols_in_repos(&self, repo_uids: &[String]) -> Result<usize, StoreError> {
        if repo_uids.is_empty() {
            return Ok(0);
        }
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("MATCH (s:Symbol) WHERE s.repo_uid IN $repos RETURN count(s)")
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut rows = conn
            .execute(
                &mut stmt,
                vec![(
                    "repos",
                    Value::List(
                        lbug::LogicalType::String,
                        repo_uids.iter().cloned().map(Value::String).collect(),
                    ),
                )],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        Ok(rows
            .next()
            .map(|row| extract_i64(&row, 0))
            .transpose()?
            .unwrap_or(0)
            .max(0) as usize)
    }

    /// Every section's `(uid, note_uid, start_line, end_line)`, in one scan.
    /// nw-675: the code-link reconciler attributes mentions to sections by
    /// line; one query instead of one `sections_in_note` per note.
    pub fn list_section_spans(&self) -> Result<Vec<(String, String, u32, u32)>, StoreError> {
        let conn = self.conn()?;
        let rows = conn
            .query("MATCH (s:Section) RETURN s.uid, s.note_uid, s.start_line, s.end_line")
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push((
                extract_string(&row, 0)?,
                extract_string(&row, 1)?,
                u32::try_from(extract_i64(&row, 2)?).unwrap_or(0),
                u32::try_from(extract_i64(&row, 3)?).unwrap_or(0),
            ));
        }
        Ok(out)
    }

    /// Count of all wikilink edges (to either Note or Heading). Cheap status
    /// summary — does two separate queries since LadybugDB splits the
    /// logical WIKILINK into two physical REL tables.
    /// Count of `UnresolvedWikilink` NODES — distinct (source section, target
    /// text) pairs.
    ///
    /// nw-345: this is the population that sits between the two the product
    /// reports, and it was never reported anywhere, which is why the gap
    /// between the indexer's number and `doc-stats`' is not a clean factor.
    /// The node uid is derived from the source section plus the target text, so
    /// two identical links in ONE section collapse to one node on insert, while
    /// `broken_wikilinks` dedupes again to (source NOTE, text). Three
    /// populations, one word.
    ///
    /// OCCURRENCES — one per link instance in the parse — are deliberately not
    /// obtainable here. The graph does not store them: it stores one node per
    /// (section, target). Only the indexer can report occurrences, and it does.
    pub fn count_unresolved_wikilink_nodes(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        match conn.query("MATCH (u:UnresolvedWikilink) RETURN u.uid") {
            Ok(result) => Ok(result.count()),
            Err(e) => {
                tracing::trace!("count_unresolved_wikilink_nodes: query skipped: {e}");
                Ok(0)
            }
        }
    }

    pub fn count_wikilink_edges(&self) -> Result<usize, StoreError> {
        let conn = self.conn()?;
        let to_notes = conn
            .query("MATCH ()-[r:WIKILINK_TO_NOTE]->() RETURN r")
            .map_err(|e| StoreError::Query(e.to_string()))?
            .count();
        let to_headings = conn
            .query("MATCH ()-[r:WIKILINK_TO_HEADING]->() RETURN r")
            .map_err(|e| StoreError::Query(e.to_string()))?
            .count();
        Ok(to_notes + to_headings)
    }

    /// Look up a single Vault by UID. Used by tools that need to translate
    /// a Note's vault-relative `file_path` into an on-disk absolute path.
    pub fn lookup_vault(&self, uid: &str) -> Result<Vault, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (v:Vault {uid: $uid}) RETURN v.uid, v.name, v.root_path, v.instance_id";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => Ok(Vault {
                uid: extract_string(&row, 0)?,
                name: extract_source_display_name(&row, 1)?,
                root_path: extract_string(&row, 2)?,
                instance_id: extract_string(&row, 3)?,
            }),
            None => Err(StoreError::NotFound),
        }
    }

    /// Look up notes by title (case-insensitive exact match).
    pub fn lookup_notes_by_title(&self, title: &str) -> Result<Vec<Note>, StoreError> {
        let all = self.list_notes(None)?;
        let needle = title.to_lowercase();
        Ok(all
            .into_iter()
            .filter(|n| n.title.to_lowercase() == needle)
            .collect())
    }

    /// Find every Note that links *to* `note_uid` via a WIKILINK_TO_NOTE
    /// edge or via a WIKILINK_TO_HEADING edge whose heading belongs to the
    /// target note. Returns the source note (the linker), the section it
    /// came from, and the link confidence + display string.
    pub fn wikilink_sources_to_note(&self, note_uid: &str) -> Result<Vec<BacklinkRow>, StoreError> {
        let conn = self.conn()?;
        let mut rows = Vec::new();

        // Path 1: direct WIKILINK_TO_NOTE edges.
        // Traverse: source Note ← NOTE_HAS_SECTION ← Section -[r:WIKILINK_TO_NOTE]→ target Note.
        let q1 = "MATCH (src:Note)-[:NOTE_HAS_SECTION]->(s:Section)-[r:WIKILINK_TO_NOTE]->(n:Note {uid: $uid}) \
                  RETURN src.uid, src.title, src.file_path, s.uid, r.confidence, r.display";
        let mut stmt1 = conn
            .prepare(q1)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result1 = conn
            .execute(
                &mut stmt1,
                vec![("uid", Value::String(note_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        for row in result1 {
            let source_note_uid = extract_string(&row, 0)?;
            let source_note_title = extract_string(&row, 1)?;
            let source_note_path = extract_string(&row, 2)?;
            let source_section_uid = extract_string(&row, 3)?;
            let confidence = extract_f64(&row, 4)? as f32;
            let display = extract_opt_string(&row, 5)?;
            rows.push(BacklinkRow {
                source_note_uid,
                source_note_title,
                source_note_path,
                source_section_uid,
                confidence,
                display,
            });
        }

        // Path 2: WIKILINK_TO_HEADING edges whose heading belongs to the target note.
        // Traverse: source Note ← NOTE_HAS_SECTION ← Section -[r:WIKILINK_TO_HEADING]→ Heading ← NOTE_HAS_HEADING ← target Note.
        let q2 = "MATCH (src:Note)-[:NOTE_HAS_SECTION]->(s:Section)-[r:WIKILINK_TO_HEADING]->(h:Heading {note_uid: $uid}) \
                  RETURN src.uid, src.title, src.file_path, s.uid, r.confidence, r.display";
        match conn.prepare(q2) {
            Ok(mut stmt2) => {
                let result2 = conn
                    .execute(
                        &mut stmt2,
                        vec![("uid", Value::String(note_uid.to_string()))],
                    )
                    .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
                let mut seen_sources: std::collections::HashSet<String> = rows
                    .iter()
                    .map(|r| format!("{}:{}", r.source_note_uid, r.source_section_uid))
                    .collect();
                for row in result2 {
                    let source_note_uid = extract_string(&row, 0)?;
                    let source_section_uid = extract_string(&row, 3)?;
                    let key = format!("{source_note_uid}:{source_section_uid}");
                    if seen_sources.contains(&key) {
                        continue; // Already found via direct note link.
                    }
                    seen_sources.insert(key);
                    let source_note_title = extract_string(&row, 1)?;
                    let source_note_path = extract_string(&row, 2)?;
                    let confidence = extract_f64(&row, 4)? as f32;
                    let display = extract_opt_string(&row, 5)?;
                    rows.push(BacklinkRow {
                        source_note_uid,
                        source_note_title,
                        source_note_path,
                        source_section_uid,
                        confidence,
                        display,
                    });
                }
            }
            Err(e) => {
                // WIKILINK_TO_HEADING table may not exist (no heading wikilinks indexed).
                tracing::debug!("wikilink_sources_to_note: heading path skipped: {e}");
            }
        }

        Ok(rows)
    }

    /// Look up a single note by UID.
    pub fn lookup_note(&self, uid: &str) -> Result<Note, StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (n:Note {{uid: $uid}}) RETURN {NOTE_COLUMNS}");
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => row_to_note(&row),
            None => Err(StoreError::NotFound),
        }
    }

    /// Note-get delivery projection. Complete ordinary frontmatter is retained;
    /// oversized frontmatter is unavailable, and raw YAML is not hydrated.
    /// The generic lookup remains the full-content CLI/backlinks contract.
    pub fn lookup_note_for_delivery(
        &self,
        uid: &str,
        frontmatter_bytes: usize,
    ) -> Result<(Note, bool), StoreError> {
        let conn = self.conn()?;
        let columns = NOTE_COLUMNS
            .replace("n.frontmatter,", &format!("CASE WHEN size(n.frontmatter) <= {frontmatter_bytes} THEN n.frontmatter ELSE '' END,"))
            .replace("n.frontmatter_raw", "''");
        let q = format!(
            "MATCH (n:Note {{uid: $uid}}) RETURN {columns}, CASE WHEN n.frontmatter IS NULL THEN true ELSE size(n.frontmatter) <= {frontmatter_bytes} END"
        );
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare bounded note: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.into()))])
            .map_err(|e| StoreError::Query(format!("bounded note: {e}")))?;
        let row = result.next().ok_or(StoreError::NotFound)?;
        let mut note = row_to_note(&row)?;
        let complete = matches!(row.get(12), Some(Value::Bool(true)))
            && note
                .frontmatter
                .as_ref()
                .is_none_or(|text| text.len() <= frontmatter_bytes);
        if !complete {
            note.frontmatter = None;
        }
        Ok((note, complete))
    }

    /// Read only direct seed identity and retrieval labels, avoiding note bodies and
    /// complete symbol records. Missing UIDs are absent; blank labels remain present.
    /// Callers bound batches and preserve their own input order and duplicates.
    pub fn brain_seed_labels(&self, uids: &[&str]) -> Result<HashMap<String, String>, StoreError> {
        let conn = self.conn()?;
        let mut labels = HashMap::new();
        for (prefix, table, field) in [("sym:", "Symbol", "name"), ("note:", "Note", "title")] {
            let selected: Vec<&str> = uids
                .iter()
                .copied()
                .filter(|uid| uid.starts_with(prefix))
                .collect();
            for chunk in selected.chunks(256) {
                let mut stmt = conn.prepare(&format!(
                    "UNWIND $uids AS want_uid MATCH (n:{table} {{uid: want_uid}}) RETURN n.uid, n.{field}"
                )).map_err(|e| StoreError::Query(format!("prepare seed labels: {e}")))?;
                let rows = conn
                    .execute(
                        &mut stmt,
                        vec![(
                            "uids",
                            Value::List(
                                lbug::LogicalType::String,
                                chunk
                                    .iter()
                                    .map(|uid| Value::String((*uid).into()))
                                    .collect(),
                            ),
                        )],
                    )
                    .map_err(|e| StoreError::Query(format!("seed labels: {e}")))?;
                for row in rows {
                    labels.insert(extract_string(&row, 0)?, extract_string(&row, 1)?);
                }
            }
        }
        Ok(labels)
    }

    /// Batch primary-key-oriented note hydration for derived-index hits.
    pub fn lookup_notes_by_uids(&self, uids: &[String]) -> Result<Vec<Note>, StoreError> {
        // nw-141: primary-key probes via UNWIND, not a disjunction of equality
        // predicates. An OR chain is a single non-EQUALS predicate to the
        // planner, so it is never rewritten into a PRIMARY_KEY_SCAN and each
        // chunk degenerates to a full table scan. See lookup_symbols_by_uids.
        const CHUNK: usize = 256;
        let conn = self.conn()?;
        let mut notes = Vec::with_capacity(uids.len());
        for chunk in uids.chunks(CHUNK) {
            if chunk.is_empty() {
                continue;
            }
            let in_list: String = chunk
                .iter()
                .map(|u| format!("'{}'", u.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "UNWIND [{}] AS want_uid \
                 MATCH (n:Note {{uid: want_uid}}) RETURN {}",
                in_list, NOTE_COLUMNS
            );
            let rows = conn
                .query(&query)
                .map_err(|error| StoreError::Query(format!("note UID batch: {error}")))?;
            notes.extend(
                rows.map(|row| row_to_note(&row))
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        Ok(notes)
    }

    /// Look up a single Section by UID.
    pub fn lookup_section(&self, uid: &str) -> Result<Section, StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (s:Section {{uid: $uid}}) RETURN {SECTION_COLUMNS}");
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => row_to_section(&row),
            None => Err(StoreError::NotFound),
        }
    }

    /// Look up a single Heading by UID.
    pub fn lookup_heading(&self, uid: &str) -> Result<Heading, StoreError> {
        let conn = self.conn()?;
        let q = format!("MATCH (h:Heading {{uid: $uid}}) RETURN {HEADING_COLUMNS}");
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let mut result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        match result.next() {
            Some(row) => row_to_heading(&row),
            None => Err(StoreError::NotFound),
        }
    }

    /// Returns every File node whose `repo_uid` matches `repo_uid`.
    /// Each row is `(file_uid, file_path)`.
    pub fn list_files_by_repo(&self, repo_uid: &str) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        Self::list_files_by_repo_on(&conn, repo_uid)
    }

    /// [`Self::list_files_by_repo`] on a caller-held connection, so a write
    /// transaction sees its own uncommitted File rows.
    pub fn list_files_by_repo_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let q = "MATCH (f:File) WHERE f.repo_uid = $repo RETURN f.uid, f.path";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("repo", Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result
            .map(|row| {
                let uid = extract_string(&row, 0)?;
                let path = extract_string(&row, 1)?;
                Ok((uid, path))
            })
            .collect()
    }

    /// nw-683: every repo uid holding a `File` node at exactly `path`,
    /// sorted and de-duplicated.
    pub fn repos_indexing_file(&self, path: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let q =
            "MATCH (f:File) WHERE f.path = $path RETURN DISTINCT f.repo_uid ORDER BY f.repo_uid";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![("path", Value::String(path.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| extract_string(&row, 0)).collect()
    }

    /// Every OTHER repo that shares a recorded symbol-to-symbol edge with
    /// `repo_uid`, in either direction, sorted and de-duplicated.
    ///
    /// Covers every `Symbol -> Symbol` relationship table, not only
    /// `CROSS_REPO_LINK`: a resolver can also write a cross-repo `CALLS` or
    /// `IMPORTS`, and any of them is a path an impact walk can take across the
    /// repository boundary. One query per table and direction keeps each one a
    /// plain labelled pattern.
    pub fn repos_sharing_symbol_edges(&self, repo_uid: &str) -> Result<Vec<String>, StoreError> {
        const SYMBOL_EDGE_TABLES: [&str; 9] = [
            "CALLS",
            "USES",
            "ACCESSES",
            "IMPORTS",
            "EXTENDS_SYM",
            "IMPLEMENTS_SYM",
            "INCLUDES_SYM",
            "MEMBER_OF",
            "CROSS_REPO_LINK",
        ];
        let conn = self.conn()?;
        let mut neighbours: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for table in SYMBOL_EDGE_TABLES {
            // `$repo` is the named repo's side; the other endpoint is the
            // neighbour. Both orientations, so an edge INTO the repo counts
            // as well as one out of it.
            for (own, other) in [("s", "t"), ("t", "s")] {
                let q = format!(
                    "MATCH (s:Symbol)-[:{table}]->(t:Symbol) \
                     WHERE {own}.repo_uid = $repo AND {other}.repo_uid <> $repo \
                     RETURN DISTINCT {other}.repo_uid"
                );
                let mut stmt = conn
                    .prepare(&q)
                    .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
                let result = conn
                    .execute(
                        &mut stmt,
                        vec![("repo", Value::String(repo_uid.to_string()))],
                    )
                    .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
                for row in result {
                    let uid = extract_string(&row, 0)?;
                    if !uid.is_empty() {
                        neighbours.insert(uid);
                    }
                }
            }
        }
        Ok(neighbours.into_iter().collect())
    }

    /// Every File node of `repo_uid` as `(file_path, content_hash)`.
    ///
    /// nw-664: the code watcher's startup reconciliation compares disk
    /// against the content the graph actually holds, which a watcher batch
    /// may have moved past the last full index's filemeta cache.
    pub fn list_file_hashes_by_repo(
        &self,
        repo_uid: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        Self::list_file_hashes_by_repo_on(&conn, repo_uid)
    }

    /// Read file hashes from the caller's in-flight transaction.
    pub fn list_file_hashes_by_repo_on(
        conn: &crate::db::StoreConnection<'_>,
        repo_uid: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let q = "MATCH (f:File) WHERE f.repo_uid = $repo RETURN f.path, f.content_hash";
        let mut stmt = conn
            .prepare(q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("repo", Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result
            .map(|row| Ok((extract_string(&row, 0)?, extract_string(&row, 1)?)))
            .collect()
    }

    /// Look up a single Repo by UID. Returns `None` if no such repo exists.
    pub fn lookup_repo(
        &self,
        repo_uid: &str,
    ) -> Result<Option<nestweaver_schema::Repo>, StoreError> {
        let repos = self.list_repos(None)?;
        Ok(repos.into_iter().find(|r| r.uid == repo_uid))
    }

    /// Returns the repo URL for a given repo UID, or an empty string if
    /// the repo is not found.
    pub fn repo_url_for_uid(&self, repo_uid: &str) -> Option<String> {
        self.lookup_repo(repo_uid).ok().flatten().map(|r| r.url)
    }

    /// Returns all Symbol nodes and code-level edges for clustering.
    pub fn load_code_symbols_and_edges(&self) -> Result<CodeGraph, StoreError> {
        self.load_code_symbols_and_edges_hooked(|_| {}, |_, _| {})
    }

    /// [`Self::load_code_symbols_and_edges`] with `after_query` called each
    /// time a query returns and before its rows are walked. Tests use
    /// `after_query` to let a deadline lapse mid-load and
    /// `before_relationship_query` to force a long native relationship read.
    pub(crate) fn load_code_symbols_and_edges_hooked(
        &self,
        mut after_query: impl FnMut(&crate::db::StoreConnection<'_>),
        mut before_relationship_query: impl FnMut(&str, &mut String),
    ) -> Result<CodeGraph, StoreError> {
        Self::check_read_deadline()?;
        let conn = self.conn()?;

        let q = "MATCH (s:Symbol) RETURN s.uid, s.name, s.file_path, s.kind, s.repo_uid";
        let result = conn.query(q).map_err(|e| {
            // An engine timeout surfaces as a query error: classify it first.
            if let Err(cancelled) = GraphStore::check_read_deadline() {
                return cancelled;
            }
            StoreError::Query(e.to_string())
        })?;
        after_query(&conn);
        let mut symbols = Vec::new();
        for row in result {
            GraphStore::check_read_deadline()?;
            let uid = extract_string(&row, 0)?;
            let name = extract_string(&row, 1)?;
            let file_path = extract_string(&row, 2)?;
            let kind = extract_string(&row, 3)?;
            let repo_uid = extract_string(&row, 4)?;
            symbols.push(SymbolBasic {
                uid,
                name,
                file_path,
                kind,
                repo_uid,
            });
        }

        let edge_types: Vec<&str> = nestweaver_schema::ALL_SYMBOL_EDGE_TYPES
            .iter()
            .map(|et| et.rel_table_name())
            .collect();
        let mut edges: Vec<(String, String, f64)> = Vec::new();
        for et in &edge_types {
            let mut q =
                format!("MATCH (a:Symbol)-[r:{et}]->(b:Symbol) RETURN a.uid, b.uid, r.confidence");
            before_relationship_query(et, &mut q);
            GraphStore::check_read_deadline()?;
            let result = match conn.query(&q) {
                Ok(r) => r,
                Err(e) if is_missing_relationship(&e, et) => continue,
                Err(e) => return Err(classify_relationship_read_failure(e)),
            };
            after_query(&conn);
            for row in result {
                GraphStore::check_read_deadline()?;
                let src = extract_string(&row, 0)?;
                let dst = extract_string(&row, 1)?;
                let confidence = extract_f64(&row, 2)?;
                edges.push((src, dst, confidence));
            }
        }

        Self::check_read_deadline()?;
        Ok((symbols, edges))
    }

    /// The induced code graph of `repos` and the number of visible edges cut
    /// by its boundary. Out-of-scope symbols and edges never cross the store
    /// API; `visible` limits the other endpoint of a cut edge.
    pub fn load_code_graph_for_repos(
        &self,
        repos: &[String],
        visible: Option<&[String]>,
    ) -> Result<(CodeGraph, usize), StoreError> {
        if repos.is_empty() {
            return Ok(((Vec::new(), Vec::new()), 0));
        }
        let conn = self.conn()?;
        let scope = || {
            Value::List(
                lbug::LogicalType::String,
                repos.iter().cloned().map(Value::String).collect(),
            )
        };
        let mut stmt = conn.prepare("MATCH (s:Symbol) WHERE s.repo_uid IN $scope RETURN s.uid, s.name, s.file_path, s.kind, s.repo_uid")
            .map_err(|e| StoreError::Query(format!("prepare scoped symbols: {e}")))?;
        let rows = conn
            .execute(&mut stmt, vec![("scope", scope())])
            .map_err(|e| StoreError::Query(format!("load scoped symbols: {e}")))?;
        let mut symbols = Vec::new();
        for row in rows {
            Self::check_read_deadline()?;
            symbols.push(SymbolBasic {
                uid: extract_string(&row, 0)?,
                name: extract_string(&row, 1)?,
                file_path: extract_string(&row, 2)?,
                kind: extract_string(&row, 3)?,
                repo_uid: extract_string(&row, 4)?,
            });
        }
        let mut edges = Vec::new();
        let mut cut = 0usize;
        let suffix = format!(
            ":{}:1",
            nestweaver_schema::uid::truncated_hash(nestweaver_schema::MODULE_OWNER_NAME)
        );
        for edge_type in nestweaver_schema::ALL_SYMBOL_EDGE_TYPES {
            Self::check_read_deadline()?;
            let table = edge_type.rel_table_name();
            let query = format!(
                "MATCH (a:Symbol)-[r:{table}]->(b:Symbol) WHERE a.repo_uid IN $scope AND b.repo_uid IN $scope RETURN a.uid, b.uid, r.confidence"
            );
            let mut stmt = conn
                .prepare(&query)
                .map_err(|e| StoreError::Query(format!("prepare scoped edges {table}: {e}")))?;
            let rows = conn
                .execute(&mut stmt, vec![("scope", scope())])
                .map_err(|e| StoreError::Query(format!("load scoped edges {table}: {e}")))?;
            for row in rows {
                Self::check_read_deadline()?;
                edges.push((
                    extract_string(&row, 0)?,
                    extract_string(&row, 1)?,
                    extract_f64(&row, 2)?,
                ));
            }
            let visibility = if visible.is_some() {
                " AND a.repo_uid IN $visible AND b.repo_uid IN $visible"
            } else {
                ""
            };
            let query = format!(
                "MATCH (a:Symbol)-[:{table}]->(b:Symbol) WHERE ((a.repo_uid IN $scope AND NOT (b.repo_uid IN $scope)) OR (b.repo_uid IN $scope AND NOT (a.repo_uid IN $scope))) AND NOT (a.uid STARTS WITH 'sym:' AND a.uid ENDS WITH $suffix) AND NOT (b.uid STARTS WITH 'sym:' AND b.uid ENDS WITH $suffix){visibility} RETURN count(*)"
            );
            let mut stmt = conn
                .prepare(&query)
                .map_err(|e| StoreError::Query(format!("prepare scoped cut edges {table}: {e}")))?;
            let mut params = vec![
                ("scope", scope()),
                ("suffix", Value::String(suffix.clone())),
            ];
            if let Some(visible) = visible {
                params.push((
                    "visible",
                    Value::List(
                        lbug::LogicalType::String,
                        visible.iter().cloned().map(Value::String).collect(),
                    ),
                ));
            }
            let rows = conn
                .execute(&mut stmt, params)
                .map_err(|e| StoreError::Query(format!("count scoped cut edges {table}: {e}")))?;
            for row in rows {
                cut = cut
                    .saturating_add(usize::try_from(extract_i64(&row, 0)?).unwrap_or(usize::MAX));
            }
        }
        Ok(((symbols, edges), cut))
    }

    /// Returns all code-level edges with their type label, confidence, and evidence.
    ///
    /// Each tuple is `(source_uid, target_uid, edge_type, confidence, evidence)`.
    /// Used by graph-export functions that need the relationship type.
    pub fn load_typed_edges(&self) -> Result<Vec<TypedEdge>, StoreError> {
        let edge_types: Vec<&str> = nestweaver_schema::ALL_SYMBOL_EDGE_TYPES
            .iter()
            .map(|et| et.rel_table_name())
            .collect();
        let mut edges: Vec<(String, String, String, f64, String)> = Vec::new();
        for et in &edge_types {
            let conn = self.conn()?;
            let q = format!(
                "MATCH (a:Symbol)-[r:{et}]->(b:Symbol) RETURN a.uid, b.uid, r.confidence, r.evidence"
            );
            let result = conn
                .query(&q)
                .map_err(|error| StoreError::Query(format!("load_typed_edges {et}: {error}")))?;
            for row in result {
                GraphStore::check_read_deadline()?;
                let src = extract_string(&row, 0)?;
                let dst = extract_string(&row, 1)?;
                let confidence = extract_f64(&row, 2)?;
                let evidence = extract_string(&row, 3).unwrap_or_default();
                edges.push((src, dst, et.to_string(), confidence, evidence));
            }
        }

        // FILE_HAS_SYMBOL (DEFINES) edges: File → Symbol
        let q = "MATCH (f:File)-[r:FILE_HAS_SYMBOL]->(s:Symbol) RETURN f.uid, s.uid";
        let conn = self.conn()?;
        let result = conn.query(q).map_err(|error| {
            StoreError::Query(format!("load_typed_edges FILE_HAS_SYMBOL: {error}"))
        })?;
        {
            for row in result {
                GraphStore::check_read_deadline()?;
                let src = extract_string(&row, 0)?;
                let dst = extract_string(&row, 1)?;
                edges.push((src, dst, "DEFINES".to_string(), 1.0, String::new()));
            }
        }

        Ok(edges)
    }

    /// Returns every vault-domain edge with its type label, in the same shape
    /// as [`load_typed_edges`](Self::load_typed_edges).
    ///
    /// nw-288. `load_typed_edges` was written for the code graph and every one
    /// of its Cypher patterns is `(a:Symbol)-[...]->(b:Symbol)` or
    /// `(f:File)-[...]->(s:Symbol)`, so it is structurally incapable of
    /// returning a vault edge. When the vault subgraph was added to `export`
    /// nothing extended it, and `--scope vault` emitted 28,254 nodes and ZERO
    /// edges against a graph with ~1,800 demonstrable wikilinks — a node list,
    /// not a subgraph.
    ///
    /// `include_code_bridges` adds the Note/Section → Symbol relations, which
    /// only belong in a scope that also declares Symbol nodes. Under
    /// `--scope vault` the caller's endpoint filter would drop them anyway;
    /// passing `false` says so rather than relying on that.
    pub fn load_vault_typed_edges(
        &self,
        include_code_bridges: bool,
    ) -> Result<Vec<TypedEdge>, StoreError> {
        let conn = self.conn()?;
        let mut edges: Vec<TypedEdge> = Vec::new();
        let relations = VAULT_RELATIONS.iter().chain(
            VAULT_CODE_BRIDGE_RELATIONS
                .iter()
                .filter(|_| include_code_bridges),
        );
        for relation in relations {
            let query = if relation.scored {
                format!(
                    "MATCH (a:{})-[r:{}]->(b:{}) RETURN a.uid, b.uid, r.confidence",
                    relation.from, relation.rel, relation.to
                )
            } else {
                format!(
                    "MATCH (a:{})-[:{}]->(b:{}) RETURN a.uid, b.uid",
                    relation.from, relation.rel, relation.to
                )
            };
            let result = match conn.query(&query) {
                Ok(result) => result,
                Err(error) => {
                    tracing::trace!(
                        "load_vault_typed_edges: {} skipped (table may not exist): {error}",
                        relation.rel
                    );
                    continue;
                }
            };
            for row in result {
                let src = extract_string(&row, 0)?;
                let dst = extract_string(&row, 1)?;
                // Structural containment carries no confidence column; a
                // wikilink whose score failed to read is still a real edge, so
                // fall back to 1.0 rather than dropping it.
                let confidence = if relation.scored {
                    extract_f64(&row, 2).unwrap_or(1.0)
                } else {
                    1.0
                };
                edges.push((
                    src,
                    dst,
                    relation.rel.to_string(),
                    confidence,
                    String::new(),
                ));
            }
        }
        Ok(edges)
    }

    /// Returns all Symbol nodes that `uid` calls or imports (outgoing edges).
    ///
    /// Follows CALLS, IMPORTS, and CROSS_REPO_LINK edges so that
    /// `flow_trace` can traverse function calls, import relationships,
    /// and cross-repo boundaries.
    ///
    /// Prefer [`callees_with_edge_types_of`](Self::callees_with_edge_types_of)
    /// for anything user-facing: this drops the edge type, and a CROSS_REPO_LINK
    /// is a cross-repo HYPOTHESIS, not an observed call.
    pub fn callees_of(&self, uid: &str) -> Result<Vec<Symbol>, StoreError> {
        Ok(self
            .callees_with_edge_types_of(uid)?
            .into_iter()
            .map(|(sym, _)| sym)
            .collect())
    }

    /// As [`callees_of`](Self::callees_of), but keeps the edge type that reached
    /// each callee.
    ///
    /// The traversal spans three very different relationships, and collapsing
    /// them was the defect: a CROSS_REPO_LINK is an INFERRED link between repos,
    /// so following it as though it were a call produced fabricated execution
    /// paths — tracing a Rust function returned JavaScript symbols from unrelated
    /// repos as its callees. Because the edge type was discarded here,
    /// `flow_trace` could not label them and a consumer had no way to tell a real
    /// call from a cross-repo guess. `impact` already returns the edge type for
    /// exactly this reason (nw-111).
    ///
    /// Returned in edge-type priority order, and de-duplicated by symbol, so a
    /// callee reachable by both CALLS and CROSS_REPO_LINK is reported as the
    /// stronger CALLS.
    pub fn callees_with_edge_types_of(
        &self,
        uid: &str,
    ) -> Result<Vec<(Symbol, String)>, StoreError> {
        let conn = self.conn()?;
        let cols = SYMBOL_COLUMNS.replace("s.", "t.");
        // Order matters: strongest evidence first, so the de-dup below keeps it.
        let edge_types = ["CALLS", "IMPORTS", "CROSS_REPO_LINK"];
        let mut all: Vec<(Symbol, String)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for et in &edge_types {
            let q = format!("MATCH (s:Symbol {{uid: $uid}})-[:{et}]->(t:Symbol) RETURN {cols}");
            let mut stmt = conn
                .prepare(&q)
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let result = conn
                .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            for row in result {
                let sym = row_to_symbol(&row)?;
                if seen.insert(sym.uid.clone()) {
                    all.push((sym, (*et).to_string()));
                }
            }
        }
        Ok(all)
    }

    /// Visible forward adjacency bounded before symbol hydration. The extra
    /// row is a work-stop witness, not a claim of the complete omitted total.
    pub fn flow_callees_bounded(
        &self,
        uid: &str,
        limit: usize,
        visible: Option<&HashSet<String>>,
    ) -> Result<BoundedFlowCallees, StoreError> {
        let conn = self.conn()?;
        let cols = SYMBOL_COLUMNS
            .replace("s.", "t.")
            .replace("t.signature", "''")
            .replace("t.summary", "''");
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        let mut redacted = 0;
        let mut cut = false;
        if let Some(repos) = visible {
            let repos = Value::List(
                lbug::LogicalType::String,
                repos.iter().cloned().map(Value::String).collect(),
            );
            let mut stmt = conn.prepare("MATCH (s:Symbol {uid:$uid})-[:CALLS|IMPORTS|CROSS_REPO_LINK]->(t:Symbol) WHERE NOT t.repo_uid IN $visible RETURN count(DISTINCT t.uid)").map_err(|e| StoreError::Query(e.to_string()))?;
            if let Some(row) = conn
                .execute(
                    &mut stmt,
                    vec![("uid", Value::String(uid.to_owned())), ("visible", repos)],
                )
                .map_err(|e| StoreError::Query(e.to_string()))?
                .next()
            {
                redacted = usize::try_from(extract_i64(&row, 0)?).unwrap_or(0);
            }
        }
        for et in ["CALLS", "IMPORTS", "CROSS_REPO_LINK"] {
            let visibility = if visible.is_some() {
                " AND t.repo_uid IN $visible"
            } else {
                ""
            };
            let mut params = vec![("uid", Value::String(uid.to_owned()))];
            if let Some(repos) = visible {
                let mut repos: Vec<_> = repos.iter().cloned().collect();
                repos.sort();
                params.push((
                    "visible",
                    Value::List(
                        lbug::LogicalType::String,
                        repos.into_iter().map(Value::String).collect(),
                    ),
                ));
            }
            let mut excluded: Vec<_> = seen.iter().cloned().collect();
            excluded.sort();
            params.push((
                "seen",
                Value::List(
                    lbug::LogicalType::String,
                    excluded.into_iter().map(Value::String).collect(),
                ),
            ));
            let remaining = limit.saturating_sub(all.len());
            let mut stmt = conn.prepare(&format!("MATCH (s:Symbol {{uid:$uid}})-[:{et}]->(t:Symbol) WHERE NOT t.uid IN $seen{visibility} RETURN {cols} ORDER BY t.uid LIMIT {}",remaining + 1)).map_err(|e| StoreError::Query(e.to_string()))?;
            let result = conn
                .execute(&mut stmt, params)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            for row in result {
                let symbol = row_to_symbol(&row)?;
                if !seen.insert(symbol.uid.clone()) {
                    continue;
                }
                if all.len() == limit {
                    cut = true;
                    break;
                }
                all.push((symbol, et.to_owned()));
            }
            if cut {
                break;
            }
        }
        Ok((all, redacted, cut))
    }

    /// Bounded class method selection with a count-only complete population.
    pub fn flow_methods_bounded(
        &self,
        root: &Symbol,
        limit: usize,
        visible: Option<&HashSet<String>>,
    ) -> Result<(Vec<Symbol>, usize), StoreError> {
        let conn = self.conn()?;
        let mut params = vec![
            ("uid", Value::String(root.uid.clone())),
            ("path", Value::String(root.file_path.clone())),
            ("repo", Value::String(root.repo_uid.clone())),
        ];
        let visibility = if let Some(repos) = visible {
            let mut repos: Vec<_> = repos.iter().cloned().collect();
            repos.sort();
            params.push((
                "visible",
                Value::List(
                    lbug::LogicalType::String,
                    repos.into_iter().map(Value::String).collect(),
                ),
            ));
            " AND t.repo_uid IN $visible"
        } else {
            ""
        };
        let members = format!(
            "MATCH (t:Symbol)-[:MEMBER_OF]->(s:Symbol {{uid:$uid}}) WHERE true{visibility}"
        );
        let mut stmt = conn
            .prepare(&format!("{members} RETURN count(t)"))
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let member_count = match conn
            .execute(
                &mut stmt,
                params
                    .iter()
                    .filter(|(name, _)| *name != "path" && *name != "repo")
                    .cloned()
                    .collect(),
            )
            .map_err(|e| StoreError::Query(e.to_string()))?
            .next()
        {
            Some(row) => extract_i64(&row, 0)?,
            None => 0,
        };
        let prefix = if member_count > 0 {
            format!("{members} AND (t.kind = 'Method' OR t.kind = 'Function')")
        } else {
            let mut stmt = conn.prepare(&format!("MATCH (t:Symbol) WHERE t.file_path=$path AND t.repo_uid=$repo AND t.kind='Class' AND t.uid<>$uid AND t.start_line>{} AND t.end_line<{}{visibility} RETURN t.start_line,t.end_line ORDER BY t.uid LIMIT 65",root.start_line,root.end_line)).map_err(|e| StoreError::Query(e.to_string()))?;
            let ranges: Vec<_> = conn
                .execute(&mut stmt, params.clone())
                .map_err(|e| StoreError::Query(e.to_string()))?
                .map(|row| Ok((extract_i64(&row, 0)?, extract_i64(&row, 1)?)))
                .collect::<Result<_, StoreError>>()?;
            if ranges.len() > 64 {
                return Err(StoreError::Query("flow_trace class fallback exceeded the nested-container work budget; trace a specific method UID".into()));
            }
            let exclude: String = ranges
                .iter()
                .map(|(start, end)| {
                    format!(" AND NOT (t.start_line>={start} AND t.start_line<={end})")
                })
                .collect();
            format!(
                "MATCH (t:Symbol) WHERE t.file_path=$path AND t.repo_uid=$repo AND t.uid<>$uid AND (t.kind='Method' OR t.kind='Function') AND t.start_line>{} AND t.start_line<={}{visibility}{exclude}",
                root.start_line, root.end_line
            )
        };
        let params: Vec<_> = params
            .into_iter()
            .filter(|(name, _)| {
                (*name != "path" || prefix.contains("$path"))
                    && (*name != "repo" || prefix.contains("$repo"))
            })
            .collect();
        let mut stmt = conn
            .prepare(&format!("{prefix} RETURN count(t)"))
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let total = match conn
            .execute(&mut stmt, params.clone())
            .map_err(|e| StoreError::Query(e.to_string()))?
            .next()
        {
            Some(row) => usize::try_from(extract_i64(&row, 0)?).unwrap_or(0),
            None => 0,
        };
        let cols = SYMBOL_COLUMNS
            .replace("s.", "t.")
            .replace("t.signature", "''")
            .replace("t.summary", "''");
        let mut stmt = conn
            .prepare(&format!(
                "{prefix} RETURN {cols} ORDER BY t.start_line,t.uid LIMIT {limit}"
            ))
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let methods = conn
            .execute(&mut stmt, params)
            .map_err(|e| StoreError::Query(e.to_string()))?
            .map(|row| row_to_symbol(&row))
            .collect::<Result<_, _>>()?;
        Ok((methods, total))
    }

    /// Returns direct members of a class/container via MEMBER_OF edges.
    pub fn members_of(&self, uid: &str) -> Result<Vec<Symbol>, StoreError> {
        let conn = self.conn()?;
        let cols = SYMBOL_COLUMNS.replace("s.", "t.");
        let q = format!("MATCH (t:Symbol)-[:MEMBER_OF]->(s:Symbol {{uid: $uid}}) RETURN {cols}");
        let mut stmt = conn
            .prepare(&q)
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(&mut stmt, vec![("uid", Value::String(uid.to_string()))])
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        result.map(|row| row_to_symbol(&row)).collect()
    }

    /// Expand each requested tag to itself plus every nested descendant.
    ///
    /// nw-172: `#project` matched only the literal tag `project`, so a filter
    /// on a PARENT that exists in the hierarchy returned zero — indistinguishable
    /// from "no such tag" — while `project/nestweaver` returned 46. A silent
    /// zero for a tag that demonstrably has children is the defect.
    ///
    /// Descendants-by-default matches what Obsidian's own search does for a
    /// parent tag, which is the behaviour a vault user arrives with. (Obsidian
    /// is not uniformly consistent here — its Bases `tags.contains()` is
    /// exact-only, and that inconsistency is an active complaint — so the
    /// argument is the silent zero, not "Obsidian does it".)
    ///
    /// Separator is `/`, matching the nested-tag syntax. `project` expands to
    /// `project` and `project/*`, but never to `projects` — a prefix match
    /// without the separator would silently widen the filter to unrelated tags.
    pub fn expand_tags_with_descendants(
        &self,
        tag_names: &[String],
    ) -> Result<Vec<String>, StoreError> {
        if tag_names.is_empty() {
            return Ok(Vec::new());
        }
        let all = self.list_tags(None)?;
        let mut expanded: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for requested in tag_names {
            // Tag names are stored LOWERCASED (`index_md.rs` canonicalizes at
            // both construction sites), so a raw comparison silently misses
            // every mixed-case request: a note tagged `#Project/NestWeaver` is
            // stored as `project/nestweaver`, and `tags=["Project"]` matched
            // nothing while `brain_tag_graph {"tag":"Project"}` — which
            // lowercases — reported it. Same rule, opposite answers.
            let requested = requested.trim_start_matches('#').to_lowercase();
            let requested = requested.as_str();
            let prefix = format!("{requested}/");
            for tag in &all {
                if (tag.name == requested || tag.name.starts_with(&prefix))
                    && seen.insert(tag.name.clone())
                {
                    expanded.push(tag.name.clone());
                }
            }
            // A requested tag that matches nothing at all is still passed
            // through, so the caller's own "no such tag" handling still fires
            // rather than being masked by an empty expansion.
            if seen.insert(requested.to_string()) {
                expanded.push(requested.to_string());
            }
        }
        Ok(expanded)
    }

    /// Returns the set of Note UIDs that are tagged with any of the given tag
    /// names, INCLUDING their nested descendants (see
    /// [`expand_tags_with_descendants`]).
    ///
    /// [`expand_tags_with_descendants`]: Self::expand_tags_with_descendants
    pub fn list_note_uids_with_tags(
        &self,
        tag_names: &[String],
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let tag_names = &self.expand_tags_with_descendants(tag_names)?;
        let conn = self.conn()?;
        let mut uids = std::collections::HashSet::new();
        for tag_name in tag_names {
            let q = "MATCH (n:Note)-[:NOTE_TAGGED_WITH]->(t:Tag {name: $name}) RETURN n.uid";
            let mut stmt = conn
                .prepare(q)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            let result = conn
                .execute(&mut stmt, vec![("name", Value::String(tag_name.clone()))])
                .map_err(|e| StoreError::Query(e.to_string()))?;
            for row in result {
                if let Some(Value::String(uid)) = row.first() {
                    uids.insert(uid.clone());
                }
            }
        }
        Ok(uids)
    }

    /// Returns the set of Section UIDs that are tagged with any of the given
    /// tag names, INCLUDING their nested descendants.
    pub fn list_section_uids_with_tags(
        &self,
        tag_names: &[String],
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let tag_names = &self.expand_tags_with_descendants(tag_names)?;
        let conn = self.conn()?;
        let mut uids = std::collections::HashSet::new();
        for tag_name in tag_names {
            let q = "MATCH (s:Section)-[:SECTION_TAGGED_WITH]->(t:Tag {name: $name}) RETURN s.uid";
            let mut stmt = conn
                .prepare(q)
                .map_err(|e| StoreError::Query(e.to_string()))?;
            let result = conn
                .execute(&mut stmt, vec![("name", Value::String(tag_name.clone()))])
                .map_err(|e| StoreError::Query(e.to_string()))?;
            for row in result {
                if let Some(Value::String(uid)) = row.first() {
                    uids.insert(uid.clone());
                }
            }
        }
        Ok(uids)
    }

    /// Returns the set of Note UIDs whose `modified_at` is >= `since` (ISO 8601 string).
    /// If the Note table doesn't exist yet, returns an empty set (trace-level log).
    pub fn list_note_uids_modified_since(
        &self,
        since: &str,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn()?;
        // parse_since deliberately floors to a second. Pad that UTC boundary
        // so precise ...SS.123Z rows sort after it, while legacy ...SSZ rows
        // remain included. Do not change the caller's documented floor.
        let boundary = if since.len() == 20 && since.ends_with('Z') {
            format!("{}.000000000Z", &since[..19])
        } else {
            since.to_string()
        };
        let q = "MATCH (n:Note) WHERE n.modified_at >= $since RETURN n.uid";
        let mut stmt = match conn.prepare(q) {
            Ok(s) => s,
            Err(e) if e.to_string().contains("Table Note does not exist.") => {
                return Ok(std::collections::HashSet::new());
            }
            Err(e) => return Err(StoreError::Query(e.to_string())),
        };
        let result = conn.execute(&mut stmt, vec![("since", Value::String(boundary))])?;
        let mut uids = std::collections::HashSet::new();
        for row in result {
            if let Some(Value::String(uid)) = row.first() {
                uids.insert(uid.clone());
            }
        }
        Ok(uids)
    }

    /// Returns the set of Section UIDs whose parent Note has `modified_at` >= `since`.
    /// Joins through Note → Section via `note_uid`. If the tables don't exist, returns empty set.
    pub fn list_section_uids_modified_since(
        &self,
        since: &str,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        // Get the note UIDs first, then collect all section UIDs for those notes.
        let note_uids = self.list_note_uids_modified_since(since)?;
        if note_uids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let conn = self.conn()?;
        let mut uids = std::collections::HashSet::new();
        for note_uid in &note_uids {
            let q = "MATCH (s:Section) WHERE s.note_uid = $nid RETURN s.uid";
            let mut stmt = match conn.prepare(q) {
                Ok(s) => s,
                Err(e) if e.to_string().contains("Table Section does not exist.") => continue,
                Err(e) => return Err(StoreError::Query(e.to_string())),
            };
            let result = conn.execute(&mut stmt, vec![("nid", Value::String(note_uid.clone()))])?;
            for row in result {
                if let Some(Value::String(uid)) = row.first() {
                    uids.insert(uid.clone());
                }
            }
        }
        Ok(uids)
    }

    /// Returns the set of all symbol UIDs that are the target of at least one
    /// CALLS edge. Single bulk query instead of per-symbol lookups.
    pub fn all_callee_uids(&self) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (:Symbol)-[:CALLS]->(t:Symbol) RETURN DISTINCT t.uid";
        let result = conn
            .query(q)
            .map_err(|e| StoreError::Query(e.to_string()))?;
        let mut uids = std::collections::HashSet::new();
        for row in result {
            if let Ok(uid) = extract_string(&row, 0) {
                uids.insert(uid);
            }
        }
        Ok(uids)
    }

    /// List all Project nodes.
    pub fn list_projects(&self) -> Result<Vec<Project>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (p:Project) RETURN p.uid, p.name, p.summary, p.instance_id";
        let result = conn
            .query(q)
            .map_err(|e| StoreError::Query(e.to_string()))?;
        result
            .map(|row| {
                Ok(Project {
                    uid: extract_string(&row, 0)?,
                    name: extract_string(&row, 1)?,
                    summary: extract_opt_string(&row, 2)?,
                    instance_id: extract_string(&row, 3)?,
                })
            })
            .collect()
    }

    /// Return whether a Project UID is currently present in the graph.
    ///
    /// This narrow lookup is used to resolve an ambiguous delete transaction
    /// before removing UID-scoped sidecar metadata.
    pub fn project_exists(&self, project_uid: &str) -> Result<bool, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("MATCH (p:Project {uid: $uid}) RETURN p.uid")
            .map_err(|error| StoreError::Query(format!("prepare Project liveness: {error}")))?;
        let mut rows = conn
            .execute(
                &mut stmt,
                vec![("uid", lbug::Value::String(project_uid.to_string()))],
            )
            .map_err(|error| StoreError::Query(format!("execute Project liveness: {error}")))?;
        Ok(rows.next().is_some())
    }

    /// List all Contract nodes, optionally filtered to a single repo.
    pub fn list_contracts(&self, repo_uid: Option<&str>) -> Result<Vec<Contract>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (c:Contract) RETURN c.uid, c.kind, c.verb, c.path, \
                 c.operation_id, c.repo_uid, c.source_path, c.confidence";
        let result = match conn.query(q) {
            Ok(r) => r,
            Err(e) => {
                tracing::trace!("list_contracts: query skipped (table may not exist): {e}");
                return Ok(vec![]);
            }
        };
        let mut out: Vec<Contract> = Vec::new();
        for row in result {
            let c = Contract {
                uid: extract_string(&row, 0)?,
                kind: extract_string(&row, 1)?,
                verb: extract_opt_string(&row, 2)?,
                path: extract_opt_string(&row, 3)?,
                operation_id: extract_opt_string(&row, 4)?,
                repo_uid: extract_string(&row, 5)?,
                source_path: extract_string(&row, 6)?,
                confidence: extract_f64(&row, 7)? as f32,
            };
            if let Some(want) = repo_uid
                && c.repo_uid != want
            {
                continue;
            }
            out.push(c);
        }
        Ok(out)
    }

    /// Return the (contract_uid, confidence) of every Contract a given handler
    /// symbol implements via an `IMPLEMENTS_CONTRACT` edge.
    pub fn contracts_implemented_by(
        &self,
        symbol_uid: &str,
    ) -> Result<Vec<(String, f32)>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (s:Symbol {uid: $uid})-[r:IMPLEMENTS_CONTRACT]->(c:Contract) \
                 RETURN c.uid, r.confidence";
        let mut stmt = match conn.prepare(q) {
            Ok(s) => s,
            Err(e) => {
                tracing::trace!("contracts_implemented_by: skipped (table may not exist): {e}");
                return Ok(vec![]);
            }
        };
        let result = match conn.execute(
            &mut stmt,
            vec![("uid", Value::String(symbol_uid.to_string()))],
        ) {
            Ok(r) => r,
            Err(e) => {
                tracing::trace!("contracts_implemented_by: execute skipped: {e}");
                return Ok(vec![]);
            }
        };
        result
            .map(|row| Ok((extract_string(&row, 0)?, extract_f64(&row, 1)? as f32)))
            .collect()
    }

    /// Return the set of Contract UIDs that have at least one incident
    /// `IMPLEMENTS_CONTRACT` edge (i.e. a handler claims to implement them).
    /// Used by drift diagnostics to compute the declared/implemented diff.
    pub fn list_implemented_contract_uids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (:Symbol)-[:IMPLEMENTS_CONTRACT]->(c:Contract) RETURN DISTINCT c.uid";
        let result = match conn.query(q) {
            Ok(r) => r,
            Err(e) => {
                tracing::trace!(
                    "list_implemented_contract_uids: query skipped (table may not exist): {e}"
                );
                return Ok(vec![]);
            }
        };
        result.map(|row| extract_string(&row, 0)).collect()
    }

    /// Return implemented Contract UIDs owned by one repository.
    ///
    /// Contract shapes may be identical across repositories. Drift must stay
    /// owner-local even if a damaged or partially migrated database contains
    /// an unexpected edge, so scope both the handler and Contract endpoints.
    pub fn list_implemented_contract_uids_for_repo(
        &self,
        repo_uid: &str,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = match conn.prepare(
            "MATCH (s:Symbol)-[:IMPLEMENTS_CONTRACT]->(c:Contract) \
             WHERE s.repo_uid = $repo_uid AND c.repo_uid = $repo_uid \
             RETURN DISTINCT c.uid",
        ) {
            Ok(stmt) => stmt,
            Err(error) => {
                tracing::trace!(
                    "list_implemented_contract_uids_for_repo: query skipped \
                     (table may not exist): {error}"
                );
                return Ok(vec![]);
            }
        };
        let result = match conn.execute(
            &mut stmt,
            vec![("repo_uid", Value::String(repo_uid.to_string()))],
        ) {
            Ok(result) => result,
            Err(error) => {
                tracing::trace!(
                    "list_implemented_contract_uids_for_repo: query skipped \
                     (table may not exist): {error}"
                );
                return Ok(vec![]);
            }
        };
        result.map(|row| extract_string(&row, 0)).collect()
    }

    /// Look up a Project by name (case-insensitive).
    pub fn lookup_project_by_name(&self, name: &str) -> Result<Option<Project>, StoreError> {
        let all = self.list_projects()?;
        let needle = name.to_lowercase();
        Ok(all.into_iter().find(|p| p.name.to_lowercase() == needle))
    }

    /// List Note UIDs that belong to a project via PROJECT_INCLUDES_NOTE edges.
    pub fn list_project_note_uids(&self, project_uid: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (p:Project {uid: $uid})-[:PROJECT_INCLUDES_NOTE]->(n:Note) RETURN n.uid";
        let mut stmt = match conn.prepare(q) {
            Ok(s) => s,
            Err(e) => {
                tracing::trace!("list_project_note_uids: query skipped (table may not exist): {e}");
                return Ok(vec![]);
            }
        };
        let result = match conn.execute(
            &mut stmt,
            vec![("uid", Value::String(project_uid.to_string()))],
        ) {
            Ok(r) => r,
            Err(e) => {
                tracing::trace!("list_project_note_uids: query skipped (table may not exist): {e}");
                return Ok(vec![]);
            }
        };
        Ok(result
            .filter_map(|row| match row.first() {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect())
    }

    /// A project's member repo uids (nw-678): its PROJECT_INCLUDES_REPO
    /// targets. Legacy per-symbol PROJECT_INCLUDES_SYMBOL edges are NOT
    /// widened to their repos here: a legacy membership names individual
    /// symbols, and the symbol readers union those edges as they are.
    pub fn project_member_repo_uids(&self, project_uid: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let read = (|| -> Result<Vec<String>, StoreError> {
            let mut stmt = conn
                .prepare(
                    "MATCH (p:Project {uid: $uid})-[:PROJECT_INCLUDES_REPO]->(r:Repo) RETURN r.uid",
                )
                .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
            let rows = conn
                .execute(
                    &mut stmt,
                    vec![("uid", Value::String(project_uid.to_string()))],
                )
                .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(extract_string(&row, 0)?);
            }
            Ok(out)
        })();
        // N3: see `project_link_scopes`.
        let mut repos = tolerate_missing_table(read)?;
        repos.sort();
        repos.dedup();
        Ok(repos)
    }

    /// List the Symbol UIDs that belong to a project: every symbol of its
    /// member repos (nw-678 — computed at read time from Project -> Repo, so
    /// a re-index cannot drop them).
    pub fn list_project_symbol_uids(&self, project_uid: &str) -> Result<Vec<String>, StoreError> {
        let mut uids: Vec<String> = self
            .project_symbol_rows(
                project_uid,
                "",
                Vec::new(),
                "RETURN s.uid, s.pagerank_score",
            )?
            .into_iter()
            .map(|(uid, _)| uid)
            .collect();
        uids.sort();
        uids.dedup();
        Ok(uids)
    }

    /// A project's member symbols as `(uid, pagerank_score)`, from both
    /// sources (nw-678): every symbol of its PROJECT_INCLUDES_REPO repos,
    /// and every symbol a legacy PROJECT_INCLUDES_SYMBOL edge names (not
    /// widened to that symbol's repo). `extra_where` is ANDed onto both
    /// (empty for none), `tail` is the RETURN/ORDER/LIMIT clause.
    fn project_symbol_rows(
        &self,
        project_uid: &str,
        extra_where: &str,
        extra_params: Vec<(&str, Value)>,
        tail: &str,
    ) -> Result<Vec<(String, f64)>, StoreError> {
        let member_repos = self.project_member_repo_uids(project_uid)?;
        let conn = self.conn()?;
        let mut out = Vec::new();
        let and_extra = if extra_where.is_empty() {
            String::new()
        } else {
            format!(" AND {extra_where}")
        };
        let mut queries: Vec<(String, Vec<(&str, Value)>)> = Vec::new();
        if !member_repos.is_empty() {
            let mut params = extra_params.clone();
            params.push((
                "member_repos",
                Value::List(
                    lbug::LogicalType::String,
                    member_repos.into_iter().map(Value::String).collect(),
                ),
            ));
            queries.push((
                format!("MATCH (s:Symbol) WHERE s.repo_uid IN $member_repos{and_extra} {tail}"),
                params,
            ));
        }
        let mut legacy_params = extra_params;
        legacy_params.push(("uid", Value::String(project_uid.to_string())));
        let legacy_where = if extra_where.is_empty() {
            String::new()
        } else {
            format!(" WHERE {extra_where}")
        };
        queries.push((
            format!(
                "MATCH (p:Project {{uid: $uid}})-[:PROJECT_INCLUDES_SYMBOL]->(s:Symbol)\
                 {legacy_where} {tail}"
            ),
            legacy_params,
        ));
        for (query, params) in queries {
            let read = (|| -> Result<Vec<(String, f64)>, StoreError> {
                let mut stmt = conn
                    .prepare(&query)
                    .map_err(|e| StoreError::Query(format!("prepare project symbols: {e}")))?;
                let rows = conn
                    .execute(&mut stmt, params)
                    .map_err(|e| StoreError::Query(format!("execute project symbols: {e}")))?;
                let mut found = Vec::new();
                for row in rows {
                    found.push((extract_string(&row, 0)?, extract_f64(&row, 1)?));
                }
                Ok(found)
            })();
            // N3: see `project_link_scopes`.
            out.extend(tolerate_missing_table(read)?);
        }
        Ok(out)
    }

    /// Repositories represented by a project, including explicitly selected
    /// repositories with no symbols. Legacy symbol edges contribute only their
    /// owning repository to this display list, never additional symbol members.
    pub fn project_display_repo_uids(&self, project_uid: &str) -> Result<Vec<String>, StoreError> {
        let mut repos = self.project_member_repo_uids(project_uid)?;
        repos.extend(
            self.project_legacy_symbol_repos(project_uid)?
                .into_iter()
                .map(|(_, repo)| repo),
        );
        repos.sort();
        repos.dedup();
        Ok(repos)
    }

    /// Legacy individual members as lightweight UID/repo pairs. These pairs
    /// are sufficient to combine aggregate repo counts without symbol hydration.
    pub fn project_legacy_symbol_repos(
        &self,
        project_uid: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let read = (|| -> Result<Vec<(String, String)>, StoreError> {
            let conn = self.conn()?;
            let mut stmt = conn.prepare(
                "MATCH (p:Project {uid: $uid})-[:PROJECT_INCLUDES_SYMBOL]->(s:Symbol) RETURN DISTINCT s.uid, s.repo_uid",
            ).map_err(|e| StoreError::Query(format!("prepare legacy symbol repos: {e}")))?;
            conn.execute(&mut stmt, vec![("uid", Value::String(project_uid.into()))])
                .map_err(|e| StoreError::Query(format!("legacy symbol repos: {e}")))?
                .map(|row| Ok((extract_string(&row, 0)?, extract_string(&row, 1)?)))
                .collect()
        })();
        tolerate_missing_project_relation(read, "PROJECT_INCLUDES_SYMBOL")
    }

    /// Scope and match before the database limits the result; hydrate only the
    /// selected UIDs through primary-key probes. Count includes every matching
    /// member once, including overlap between legacy and repo membership.
    pub fn workspace_symbol_page(
        &self,
        repo_uid: Option<&str>,
        project_uid: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Symbol>, usize), StoreError> {
        let _flight = (limit > 0 && query.is_none()).then(|| {
            self.pagerank_compute_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        if limit > 0 && query.is_none() && self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        let conn = self.conn()?;
        let mut predicates = Vec::new();
        let mut params = Vec::new();
        if let Some(project) = project_uid {
            let repos = self.project_member_repo_uids(project)?;
            let legacy = (|| -> Result<Vec<Value>, StoreError> {
                let mut stmt = conn.prepare(
                    "MATCH (p:Project {uid: $project})-[:PROJECT_INCLUDES_SYMBOL]->(s:Symbol) RETURN DISTINCT s.uid",
                ).map_err(|e| StoreError::Query(format!("prepare legacy members: {e}")))?;
                conn.execute(&mut stmt, vec![("project", Value::String(project.into()))])
                    .map_err(|e| StoreError::Query(format!("legacy members: {e}")))?
                    .map(|row| extract_string(&row, 0).map(Value::String))
                    .collect()
            })();
            let legacy = tolerate_missing_project_relation(legacy, "PROJECT_INCLUDES_SYMBOL")?;
            predicates.push("(s.repo_uid IN $repos OR s.uid IN $legacy)");
            params.push((
                "repos",
                Value::List(
                    lbug::LogicalType::String,
                    repos.into_iter().map(Value::String).collect(),
                ),
            ));
            params.push(("legacy", Value::List(lbug::LogicalType::String, legacy)));
        } else if let Some(repo) = repo_uid {
            predicates.push("s.repo_uid = $repo");
            params.push(("repo", Value::String(repo.into())));
        }
        if let Some(query) = query {
            predicates.push("(lower(s.name) CONTAINS $needle OR lower(s.file_path) CONTAINS $needle OR lower(s.signature) CONTAINS $needle)");
            params.push(("needle", Value::String(query.to_lowercase())));
        }
        let where_clause = if predicates.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", predicates.join(" AND "))
        };
        let mut count = conn
            .prepare(&format!(
                "MATCH (s:Symbol){where_clause} RETURN count(s.uid)"
            ))
            .map_err(|e| StoreError::Query(format!("prepare scoped symbol count: {e}")))?;
        let total = conn
            .execute(&mut count, params.clone())
            .map_err(|e| StoreError::Query(format!("scoped symbol count: {e}")))?
            .next()
            .map(|row| extract_i64(&row, 0))
            .transpose()?
            .unwrap_or(0)
            .max(0) as usize;
        if limit == 0 || total == 0 {
            return Ok((Vec::new(), total));
        }
        if query.is_none() {
            self.ensure_pagerank_loaded_locked()?;
            let mut stmt = conn
                .prepare(&format!(
                    "MATCH (s:Symbol){where_clause} RETURN s.uid, s.repo_uid, s.file_path"
                ))
                .map_err(|e| StoreError::Query(format!("prepare scoped rank metadata: {e}")))?;
            let rows = conn
                .execute(&mut stmt, params)
                .map_err(|e| StoreError::Query(format!("scoped rank metadata: {e}")))?;
            let scores = self
                .pagerank_cache
                .lock()
                .map_err(|e| StoreError::Query(format!("rank cache lock: {e}")))?;
            let Some(scores) = scores.as_ref() else {
                return Ok((Vec::new(), total));
            };
            let activity = self
                .git_activity_cache
                .lock()
                .ok()
                .and_then(|cache| cache.clone());
            let weight = self.git_activity_weight();
            let mut ranked = Vec::new();
            for row in rows {
                let uid = extract_string(&row, 0)?;
                if let Some(score) = scores.get(&uid) {
                    let repo = extract_string(&row, 1)?;
                    let path = extract_string(&row, 2)?;
                    let recency = activity
                        .as_ref()
                        .and_then(|repos| repos.get(&repo))
                        .and_then(|paths| paths.get(&path))
                        .copied();
                    ranked.push((
                        uid,
                        score * crate::ranking::git_activity_multiplier(recency, weight),
                    ));
                }
            }
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(limit);
            let mut symbols = self.batch_lookup_symbols(
                &ranked
                    .iter()
                    .map(|(uid, _)| uid.as_str())
                    .collect::<Vec<_>>(),
            )?;
            let ordered = ranked
                .into_iter()
                .map(|(uid, score)| {
                    let mut symbol = symbols.remove(&uid).ok_or_else(|| {
                        StoreError::Query(format!(
                            "ranked scoped symbol disappeared during hydration: {uid}"
                        ))
                    })?;
                    symbol.pagerank_score = Some(score);
                    Ok(symbol)
                })
                .collect::<Result<Vec<_>, StoreError>>()?;
            return Ok((ordered, total));
        }
        let match_order = if query.is_some() {
            "CASE WHEN lower(s.name) = $needle THEN 0 WHEN lower(s.name) STARTS WITH $needle THEN 1 WHEN lower(s.name) CONTAINS $needle THEN 2 ELSE 3 END ASC, "
        } else {
            ""
        };
        let mut stmt = conn.prepare(&format!(
            "MATCH (s:Symbol){where_clause} RETURN s.uid ORDER BY {match_order}s.uid ASC LIMIT $limit"
        )).map_err(|e| StoreError::Query(format!("prepare scoped symbol page: {e}")))?;
        params.push(("limit", Value::Int64(limit.min(i64::MAX as usize) as i64)));
        let uids = conn
            .execute(&mut stmt, params)
            .map_err(|e| StoreError::Query(format!("scoped symbol page: {e}")))?
            .map(|row| extract_string(&row, 0))
            .collect::<Result<Vec<_>, _>>()?;
        let mut symbols =
            self.batch_lookup_symbols(&uids.iter().map(String::as_str).collect::<Vec<_>>())?;
        let ordered = uids
            .into_iter()
            .map(|uid| {
                symbols.remove(&uid).ok_or_else(|| {
                    StoreError::Query(format!("scoped symbol disappeared during hydration: {uid}"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((ordered, total))
    }

    /// Aggregate counts without hydrating global symbol rows.
    pub fn symbol_counts_by_repo(&self) -> Result<HashMap<String, usize>, StoreError> {
        let conn = self.conn()?;
        let rows = conn
            .query("MATCH (s:Symbol) RETURN s.repo_uid, count(s.uid)")
            .map_err(|e| StoreError::Query(format!("symbol counts: {e}")))?;
        rows.map(|row| {
            Ok((
                extract_string(&row, 0)?,
                extract_i64(&row, 1)?.max(0) as usize,
            ))
        })
        .collect()
    }

    pub fn project_note_vault_uids(&self, project_uid: &str) -> Result<Vec<String>, StoreError> {
        let read = (|| -> Result<Vec<String>, StoreError> {
            let conn = self.conn()?;
            let mut stmt = conn.prepare(
                "MATCH (p:Project {uid: $project})-[:PROJECT_INCLUDES_NOTE]->(n:Note) RETURN DISTINCT n.vault_uid ORDER BY n.vault_uid",
            ).map_err(|e| StoreError::Query(format!("prepare project vaults: {e}")))?;
            conn.execute(
                &mut stmt,
                vec![("project", Value::String(project_uid.into()))],
            )
            .map_err(|e| StoreError::Query(format!("project vaults: {e}")))?
            .map(|row| extract_string(&row, 0))
            .collect()
        })();
        tolerate_missing_project_relation(read, "PROJECT_INCLUDES_NOTE")
    }

    /// Bounded note metadata selection for workspace title/path search and
    /// overview. Full note properties are fetched only for the chosen page.
    pub fn workspace_note_page(
        &self,
        project_uid: Option<&str>,
        vault_uid: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Note>, usize), StoreError> {
        let read = (|| -> Result<(Vec<Note>, usize), StoreError> {
            let conn = self.conn()?;
            let mut params = Vec::new();
            let base = if let Some(project) = project_uid {
                params.push(("project", Value::String(project.into())));
                "MATCH (p:Project {uid: $project})-[:PROJECT_INCLUDES_NOTE]->(n:Note)"
            } else {
                "MATCH (n:Note)"
            };
            let mut predicates = Vec::new();
            if let Some(vault) = vault_uid {
                params.push(("vault", Value::String(vault.into())));
                predicates.push("n.vault_uid = $vault");
            }
            if let Some(query) = query {
                params.push(("needle", Value::String(query.to_lowercase())));
                predicates.push(
                    "(lower(n.title) CONTAINS $needle OR lower(n.file_path) CONTAINS $needle)",
                );
            }
            let where_clause = if predicates.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", predicates.join(" AND "))
            };
            let mut stmt = conn
                .prepare(&format!(
                    "{base}{where_clause} RETURN count(DISTINCT n.uid)"
                ))
                .map_err(|e| StoreError::Query(format!("prepare workspace note count: {e}")))?;
            let total = conn
                .execute(&mut stmt, params.clone())
                .map_err(|e| StoreError::Query(format!("workspace note count: {e}")))?
                .next()
                .map(|row| extract_i64(&row, 0))
                .transpose()?
                .unwrap_or(0)
                .max(0) as usize;
            if limit == 0 || total == 0 {
                return Ok((Vec::new(), total));
            }
            let mut stmt = conn.prepare(&format!(
            "{base}{where_clause} RETURN DISTINCT n.uid, coalesce(n.pagerank_score, 0.0) AS rank ORDER BY rank DESC, n.uid ASC LIMIT $limit"
        )).map_err(|e| StoreError::Query(format!("prepare workspace notes: {e}")))?;
            params.push(("limit", Value::Int64(limit.min(i64::MAX as usize) as i64)));
            let uids = conn
                .execute(&mut stmt, params)
                .map_err(|e| StoreError::Query(format!("workspace notes: {e}")))?
                .map(|row| extract_string(&row, 0))
                .collect::<Result<Vec<_>, _>>()?;
            let mut notes: HashMap<_, _> = self
                .lookup_notes_by_uids(&uids)?
                .into_iter()
                .map(|note| (note.uid.clone(), note))
                .collect();
            let ordered = uids
                .into_iter()
                .map(|uid| {
                    notes.remove(&uid).ok_or_else(|| {
                        StoreError::Query(format!(
                            "workspace note disappeared during hydration: {uid}"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((ordered, total))
        })();
        if project_uid.is_some() {
            tolerate_missing_project_relation(read, "PROJECT_INCLUDES_NOTE")
        } else {
            read
        }
    }

    /// The top `limit` symbols of `repo_uid` by stored PageRank (ties by
    /// UID), plus how many symbols the repository holds in all.
    ///
    /// nw-609 review: a `repo:` context seed expands to the repository's
    /// members, and a repository can hold tens of thousands of symbols. The
    /// seed is bounded BEFORE the walk, exactly as `project_context` bounds a
    /// project with [`Self::list_project_symbol_uids_by_pagerank`]; the total
    /// is returned so the caller can disclose the cut. Unlike that twin this
    /// fails closed -- a query error, or a publication that blocks ranking,
    /// is an error, not an empty repository. The gate is PPR's own
    /// [`Self::index_publication_blocks_ranking`], not the raw dirty marker:
    /// a young brain-watcher batch (nw-475 Q7) is answered through, exactly
    /// as it is for every other seed's walk. A never-ranked symbol (NULL
    /// score) ranks as 0.0, so it cannot top the cut by sorting first.
    pub fn repo_symbol_seed_candidates(
        &self,
        repo_uid: &str,
        limit: usize,
    ) -> Result<(Vec<String>, usize), StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        let conn = self.conn()?;
        let mut count_stmt = conn
            .prepare("MATCH (s:Symbol) WHERE s.repo_uid = $repo RETURN count(s.uid)")
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let total = conn
            .execute(
                &mut count_stmt,
                vec![("repo", Value::String(repo_uid.to_string()))],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?
            .next()
            .map(|row| extract_i64(&row, 0))
            .transpose()?
            .unwrap_or(0)
            .max(0) as usize;
        if limit == 0 || total == 0 {
            return Ok((Vec::new(), total));
        }
        let mut stmt = conn
            .prepare(
                "MATCH (s:Symbol) WHERE s.repo_uid = $repo \
                 RETURN s.uid ORDER BY coalesce(s.pagerank_score, 0.0) DESC, s.uid ASC LIMIT $limit",
            )
            .map_err(|e| StoreError::Query(format!("prepare: {e}")))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![
                    ("repo", Value::String(repo_uid.to_string())),
                    ("limit", Value::Int64(limit as i64)),
                ],
            )
            .map_err(|e| StoreError::Query(format!("execute: {e}")))?;
        let mut uids = Vec::new();
        for row in result {
            uids.push(extract_string(&row, 0)?);
        }
        Ok((uids, total))
    }

    /// Return up to `limit` Symbol UIDs from a project, ranked by PageRank descending.
    ///
    /// Used by `project-context` to seed PPR with the architecturally
    /// important symbols. Seeding them directly is the only way for member
    /// symbols to survive the `min_score` filter — a project that declares
    /// many repos fans out across tens of thousands of
    /// `PROJECT_INCLUDES_SYMBOL` edges, leaving each individual symbol below
    /// threshold when only the project node is seeded.
    ///
    /// `path_prefix`/`repos` restrict the candidate set BEFORE `ORDER BY`
    /// and `LIMIT` apply (nw-470) — filtering after the cut starves a
    /// restrictive `path_prefix`/`repos` of candidates it never saw, because
    /// on a project the size of `nestweaver` almost none of a given
    /// subdirectory's symbols land in the *global* top-`limit`-by-PageRank
    /// set. `s.file_path STARTS WITH $path_prefix` mirrors
    /// `node_scope::retain_nodes_under_path_prefix`'s
    /// `location.starts_with(prefix)` semantics: a symbol's rendered
    /// `location` is `format!("{file_path}:{start_line}")`
    /// (`query::render_brain_node`), not bare `file_path`, but the two are
    /// interchangeable for a `STARTS WITH` prefix test as long as the prefix
    /// itself never runs past the `file_path` portion into the `:line`
    /// suffix — true for every real caller, which only ever passes a
    /// directory/file-path fragment. `path_prefix: None` means "no path
    /// restriction", matching the pre-nw-470 unfiltered behavior exactly.
    ///
    /// `repos` has TWO distinct empty states that must not be confused:
    /// `repos: None` means "no repo restriction" (every repo is a
    /// candidate, same as omitting the argument). `repos: Some(&[])` means
    /// "zero repos selected", which matches NO symbols — this mirrors the
    /// existing MCP-layer contract for an explicit `"repos": []` argument:
    /// `resolve_repo_filter` (`crates/nestweaver-engine/src/node_scope.rs`)
    /// resolves an empty selector list to `Ok(HashSet::new())` (not an
    /// error, not "unrestricted"), and the post-hoc
    /// `retain_nodes_in_repos` then keeps nothing because no UID is ever a
    /// member of the empty set. `Some(&[])` here reaches the database as a
    /// genuine `s.repo_uid IN $repos` predicate bound to an empty LIST
    /// value (confirmed executable, not silently caught by this function's
    /// generic query-error fallback) — it is not special-cased in Rust
    /// because the underlying query engine already returns zero rows for
    /// an empty-list `IN`, which is the correct answer on its own.
    pub fn list_project_symbol_uids_by_pagerank(
        &self,
        project_uid: &str,
        limit: usize,
        path_prefix: Option<&str>,
        repos: Option<&[String]>,
    ) -> Result<Vec<String>, StoreError> {
        let _flight = self
            .pagerank_compute_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // nw-678: a dirty publication used to return Ok(vec![]) here, and a
        // project answered with no code at all, indistinguishable from a
        // project that has none. Refuse like every other ranked read (the
        // watcher-batch exception included).
        if self.index_publication_blocks_ranking() {
            self.invalidate_unowned_ranking_caches_locked();
            return Err(StoreError::RankingUnavailable);
        }
        if limit == 0 {
            return Ok(vec![]);
        }
        let mut predicates: Vec<&str> = Vec::new();
        let mut params: Vec<(&str, Value)> = vec![("limit", Value::Int64(limit as i64))];
        if let Some(prefix) = path_prefix {
            predicates.push("s.file_path STARTS WITH $path_prefix");
            params.push(("path_prefix", Value::String(prefix.to_string())));
        }
        if let Some(repo_uids) = repos {
            predicates.push("s.repo_uid IN $repos");
            params.push((
                "repos",
                Value::List(
                    lbug::LogicalType::String,
                    repo_uids.iter().map(|r| Value::String(r.clone())).collect(),
                ),
            ));
        }
        let mut rows = self.project_symbol_rows(
            project_uid,
            &predicates.join(" AND "),
            params,
            "RETURN s.uid, s.pagerank_score ORDER BY s.pagerank_score DESC, s.uid ASC LIMIT $limit",
        )?;
        // Merge the two sources: best score first, each symbol once.
        rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut seen = std::collections::HashSet::new();
        Ok(rows
            .into_iter()
            .filter(|(uid, _)| seen.insert(uid.clone()))
            .map(|(uid, _)| uid)
            .take(limit)
            .collect())
    }

    /// List component Project UIDs that belong to a project via PROJECT_HAS_COMPONENT edges.
    pub fn list_project_component_uids(
        &self,
        project_uid: &str,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (p:Project {uid: $uid})-[:PROJECT_HAS_COMPONENT]->(c:Project) RETURN c.uid";
        let mut stmt = match conn.prepare(q) {
            Ok(s) => s,
            Err(e) => {
                tracing::trace!(
                    "list_project_component_uids: query skipped (table may not exist): {e}"
                );
                return Ok(vec![]);
            }
        };
        let result = match conn.execute(
            &mut stmt,
            vec![("uid", Value::String(project_uid.to_string()))],
        ) {
            Ok(r) => r,
            Err(e) => {
                tracing::trace!(
                    "list_project_component_uids: query skipped (table may not exist): {e}"
                );
                return Ok(vec![]);
            }
        };
        Ok(result
            .filter_map(|row| match row.first() {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect())
    }

    // ── Brain document-graph reads (Feature F9) ─────────────────────────────

    /// Lightweight note rows for orphan detection and topic clustering.
    /// Returns (uid, title, file_path, vault_uid, pagerank_score) per note,
    /// optionally filtered to a single vault. Empty DB → empty vec.
    pub fn list_notes_lite(&self, vault_uid: Option<&str>) -> Result<Vec<NoteLite>, StoreError> {
        let conn = self.conn()?;
        let cols = "n.uid, n.title, n.file_path, n.vault_uid, n.pagerank_score";
        let result = if let Some(vid) = vault_uid {
            let q = format!("MATCH (n:Note) WHERE n.vault_uid = $vid RETURN {cols}");
            let mut stmt = match conn.prepare(&q) {
                Ok(s) => s,
                Err(e) => {
                    tracing::trace!("list_notes_lite: query skipped (table may not exist): {e}");
                    return Ok(vec![]);
                }
            };
            match conn.execute(&mut stmt, vec![("vid", Value::String(vid.to_string()))]) {
                Ok(r) => r,
                Err(e) => {
                    tracing::trace!("list_notes_lite: execute skipped: {e}");
                    return Ok(vec![]);
                }
            }
        } else {
            let q = format!("MATCH (n:Note) RETURN {cols}");
            match conn.query(&q) {
                Ok(r) => r,
                Err(e) => {
                    tracing::trace!("list_notes_lite: query skipped (table may not exist): {e}");
                    return Ok(vec![]);
                }
            }
        };
        result
            .map(|row| {
                Ok(NoteLite {
                    uid: extract_string(&row, 0)?,
                    title: extract_string(&row, 1)?,
                    file_path: extract_string(&row, 2)?,
                    vault_uid: extract_string(&row, 3)?,
                    pagerank_score: extract_f64(&row, 4)?,
                })
            })
            .collect()
    }

    /// All Note→Note wikilink edges, as (source_note_uid, target_note_uid).
    ///
    /// Traverses source Note → NOTE_HAS_SECTION → Section -[WIKILINK_TO_NOTE]→
    /// target Note, collapsing the section hop so callers see a note-level
    /// adjacency. Self-loops (a note linking to itself) are dropped. Empty DB
    /// or a vault with no wikilinks → empty vec.
    pub fn note_wikilink_edges(&self) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (src:Note)-[:NOTE_HAS_SECTION]->(:Section)-[:WIKILINK_TO_NOTE]->(dst:Note) \
                 RETURN src.uid, dst.uid";
        let result = match conn.query(q) {
            Ok(r) => r,
            Err(e) => {
                tracing::trace!("note_wikilink_edges: query skipped (table may not exist): {e}");
                return Ok(vec![]);
            }
        };
        let mut edges = Vec::new();
        for row in result {
            let src = extract_string(&row, 0)?;
            let dst = extract_string(&row, 1)?;
            if src != dst {
                edges.push((src, dst));
            }
        }
        Ok(edges)
    }

    /// All F11 typed Note→Note relationship edges, as `(source_uid,
    /// target_uid, rel_table_name)` where `rel_table_name` is one of
    /// `SUPERSEDES`, `DEPENDS_ON`, `CAUSED_BY`, `RELATES_TO`. Generic
    /// wikilinks are NOT included. Empty DB / no typed edges → empty vec.
    pub fn typed_note_edges(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        let conn = self.conn()?;
        let mut out = Vec::new();
        for rel in ["SUPERSEDES", "DEPENDS_ON", "CAUSED_BY", "RELATES_TO"] {
            let q = format!("MATCH (a:Note)-[:{rel}]->(b:Note) RETURN a.uid, b.uid");
            let result = match conn.query(&q) {
                Ok(r) => r,
                Err(e) => {
                    tracing::trace!("typed_note_edges {rel}: query skipped: {e}");
                    continue;
                }
            };
            for row in result {
                let src = extract_string(&row, 0)?;
                let dst = extract_string(&row, 1)?;
                out.push((src, dst, rel.to_string()));
            }
        }
        Ok(out)
    }

    /// Wikilink edges whose resolution is suspect — confidence below 1.0.
    ///
    /// These are ambiguous or low-priority resolutions (the indexer splits
    /// confidence 1/N across ambiguous matches and assigns < 1.0 to alias,
    /// path-basename and proximity-narrowed matches); `candidate_count` tells
    /// an ambiguous link from a single lower-tier target. Unresolved links are not stored as edges,
    /// so this surfaces the recoverable "broken-ish" links. Each row carries
    /// the source note, the `display` link text, and the current target.
    /// Empty DB → empty vec.
    pub fn broken_wikilinks(&self) -> Result<Vec<BrokenWikilinkRow>, StoreError> {
        let conn = self.conn()?;
        // Preserve insertion order while de-duplicating: an ambiguous `[[Dup]]`
        // emits one WIKILINK_TO_NOTE edge per candidate (all confidence < 1.0),
        // which would otherwise surface as N near-identical rows. Collapse to
        // one row per (source_uid, wikilink_text).
        let mut order: Vec<(String, String)> = Vec::new();
        let mut seen: std::collections::HashMap<(String, String), BrokenWikilinkRow> =
            std::collections::HashMap::new();

        // 1. Low-confidence / ambiguous resolved links.
        let q = "MATCH (src:Note)-[:NOTE_HAS_SECTION]->(:Section)-[r:WIKILINK_TO_NOTE]->(dst:Note) \
                 WHERE r.confidence < 1.0 \
                 RETURN src.uid, src.file_path, src.title, \
                 CASE WHEN r.target = '' THEN r.display ELSE r.target END, \
                 r.confidence, dst.uid";
        match conn.query(q) {
            Ok(result) => {
                // Distinct targets per (source note, text): more than one is
                // an AMBIGUOUS link, which the dedup below would otherwise
                // make indistinguishable from a single lower-tier target.
                let mut targets: std::collections::HashMap<(String, String), HashSet<String>> =
                    std::collections::HashMap::new();
                for row in result {
                    let source_uid = extract_string(&row, 0)?;
                    let wikilink_text = extract_string(&row, 3)?;
                    let target_uid = extract_string(&row, 5)?;
                    let key = (source_uid.clone(), wikilink_text.clone());
                    targets
                        .entry(key.clone())
                        .or_default()
                        .insert(target_uid.clone());
                    if let std::collections::hash_map::Entry::Vacant(slot) = seen.entry(key.clone())
                    {
                        order.push(key);
                        slot.insert(BrokenWikilinkRow {
                            source_uid,
                            source_path: extract_string(&row, 1)?,
                            source_title: extract_string(&row, 2)?,
                            wikilink_text,
                            confidence: extract_f64(&row, 4)? as f32,
                            current_target_uid: target_uid,
                            candidate_count: 1,
                        });
                    }
                }
                for (key, distinct) in targets {
                    if let Some(row) = seen.get_mut(&key) {
                        row.candidate_count = distinct.len();
                    }
                }
            }
            Err(e) => {
                tracing::trace!(
                    "broken_wikilinks: WIKILINK query skipped (table may not exist): {e}"
                );
            }
        }

        // 2. Genuinely-unresolved links (no target note → no edge exists).
        //    These are the truly-broken links; confidence 0.0 and empty target.
        let uq = "MATCH (u:UnresolvedWikilink) \
                  RETURN u.source_note_uid, u.source_path, u.source_title, u.wikilink_text";
        match conn.query(uq) {
            Ok(result) => {
                for row in result {
                    let source_uid = extract_string(&row, 0)?;
                    let wikilink_text = extract_string(&row, 3)?;
                    let key = (source_uid.clone(), wikilink_text.clone());
                    if let std::collections::hash_map::Entry::Vacant(slot) = seen.entry(key.clone())
                    {
                        order.push(key);
                        slot.insert(BrokenWikilinkRow {
                            source_uid,
                            source_path: extract_string(&row, 1)?,
                            source_title: extract_string(&row, 2)?,
                            wikilink_text,
                            confidence: 0.0,
                            current_target_uid: String::new(),
                            candidate_count: 0,
                        });
                    }
                }
            }
            Err(e) => {
                tracing::trace!(
                    "broken_wikilinks: UnresolvedWikilink query skipped (table may not exist): {e}"
                );
            }
        }

        // nw-297: the two blocks above are appended in QUERY order — every
        // low-confidence resolution before any genuinely-unresolved link — and
        // every consumer head-truncates. On a real vault that made the default
        // 50-row page a pure sample of the BENIGN category, so `broken-links`
        // printed "0 unresolved (genuinely broken)" against 226 of them. The
        // list is grouped by category, not ranked by severity, so any head
        // slice smaller than the first group is a sample of that group alone.
        //
        // Order by severity here rather than in each of the three consumers:
        // the insertion-order dedup above stays exactly as it was, and callers
        // that page get a severity ranking instead of a query artefact.
        let mut rows: Vec<BrokenWikilinkRow> =
            order.into_iter().filter_map(|k| seen.remove(&k)).collect();
        rows.sort_by(|a, b| {
            let a_unresolved = a.current_target_uid.is_empty();
            let b_unresolved = b.current_target_uid.is_empty();
            b_unresolved
                .cmp(&a_unresolved)
                .then(
                    a.confidence
                        .partial_cmp(&b.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
                .then_with(|| a.source_path.cmp(&b.source_path))
                .then_with(|| a.wikilink_text.cmp(&b.wikilink_text))
        });
        Ok(rows)
    }

    /// Set of Note UIDs that have at least one OUTBOUND wikilink (to a note or
    /// a heading). Used by orphan detection. Empty DB → empty set.
    pub fn note_uids_with_outbound_wikilinks(
        &self,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let mut uids = std::collections::HashSet::new();
        for rel in ["WIKILINK_TO_NOTE", "WIKILINK_TO_HEADING"] {
            let q = format!(
                "MATCH (src:Note)-[:NOTE_HAS_SECTION]->(:Section)-[:{rel}]->() RETURN DISTINCT src.uid"
            );
            let result = match conn.query(&q) {
                Ok(r) => r,
                Err(e) => {
                    tracing::trace!(
                        "note_uids_with_outbound_wikilinks: {rel} skipped (table may not exist): {e}"
                    );
                    continue;
                }
            };
            for row in result {
                if let Ok(uid) = extract_string(&row, 0) {
                    uids.insert(uid);
                }
            }
        }
        Ok(uids)
    }

    /// Set of Note UIDs that are the target of at least one INBOUND wikilink.
    /// Used by orphan detection. Empty DB → empty set.
    pub fn note_uids_with_inbound_wikilinks(
        &self,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn()?;
        let mut uids = std::collections::HashSet::new();
        // Direct note targets.
        let q = "MATCH ()-[:WIKILINK_TO_NOTE]->(dst:Note) RETURN DISTINCT dst.uid";
        if let Ok(result) = conn.query(q) {
            for row in result {
                if let Ok(uid) = extract_string(&row, 0) {
                    uids.insert(uid);
                }
            }
        }
        // Heading targets count as inbound links to the heading's parent note.
        let qh = "MATCH ()-[:WIKILINK_TO_HEADING]->(h:Heading) RETURN DISTINCT h.note_uid";
        if let Ok(result) = conn.query(qh) {
            for row in result {
                if let Ok(uid) = extract_string(&row, 0) {
                    uids.insert(uid);
                }
            }
        }
        Ok(uids)
    }

    /// Tag co-occurrence: returns, per note, the set of tag names attached to
    /// it (via NOTE_TAGGED_WITH, plus SECTION_TAGGED_WITH on its sections).
    /// The caller computes co-occurrence counts. Empty DB → empty vec.
    pub fn note_tag_sets(&self) -> Result<Vec<(String, Vec<String>)>, StoreError> {
        let conn = self.conn()?;
        let mut by_note: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();

        // Note-level tags.
        let qn = "MATCH (n:Note)-[:NOTE_TAGGED_WITH]->(t:Tag) RETURN n.uid, t.name";
        let result = conn
            .query(qn)
            .map_err(|error| StoreError::Query(format!("read note tag sets: {error}")))?;
        for row in result {
            let note = extract_string(&row, 0)?;
            let tag = extract_string(&row, 1)?;
            by_note.entry(note).or_default().insert(tag);
        }
        // Section-level tags roll up to the parent note.
        let qs = "MATCH (n:Note)-[:NOTE_HAS_SECTION]->(s:Section)-[:SECTION_TAGGED_WITH]->(t:Tag) \
                  RETURN n.uid, t.name";
        let result = conn
            .query(qs)
            .map_err(|error| StoreError::Query(format!("read section tag sets: {error}")))?;
        for row in result {
            let note = extract_string(&row, 0)?;
            let tag = extract_string(&row, 1)?;
            by_note.entry(note).or_default().insert(tag);
        }

        Ok(by_note
            .into_iter()
            .map(|(note, tags)| {
                let mut v: Vec<String> = tags.into_iter().collect();
                v.sort();
                (note, v)
            })
            .collect())
    }

    /// Bounded MCP tag membership read. A cut is a lower-bound population,
    /// never proof that a tag or relationship is absent.
    pub fn note_tag_sets_bounded(
        &self,
        edge_limit: usize,
    ) -> Result<BoundedNoteTagSets, StoreError> {
        let conn = self.conn()?;
        let mut by_note: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        let mut remaining = edge_limit;
        let mut cut = false;
        let mut remaining_bytes = 14_000usize;
        for pattern in [
            "(n:Note)-[:NOTE_TAGGED_WITH]->(t:Tag)",
            "(n:Note)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(t:Tag)",
        ] {
            let oversized = conn
                .query(&format!(
                    "MATCH {pattern} WHERE size(n.uid)>512 OR size(t.name)>512 RETURN count(*)"
                ))
                .map_err(|e| StoreError::Query(format!("tag metadata size check: {e}")))?;
            for row in oversized {
                if extract_i64(&row, 0)? > 0 {
                    cut = true;
                }
            }
            let query = format!(
                "MATCH {pattern} WHERE size(n.uid)<=512 AND size(t.name)<=512 RETURN DISTINCT n.uid, t.name ORDER BY n.uid, t.name LIMIT {}",
                remaining.saturating_add(1)
            );
            let rows = conn
                .query(&query)
                .map_err(|error| StoreError::Query(format!("bounded tag membership: {error}")))?;
            for row in rows {
                if remaining == 0 {
                    cut = true;
                    break;
                }
                let note = extract_string(&row, 0)?;
                let tag = extract_string(&row, 1)?;
                let bytes = note.len().saturating_add(tag.len());
                if bytes > remaining_bytes {
                    cut = true;
                    break;
                }
                remaining_bytes -= bytes;
                by_note.entry(note).or_default().insert(tag);
                remaining -= 1;
            }
        }
        Ok((
            by_note
                .into_iter()
                .map(|(uid, tags)| (uid, tags.into_iter().collect()))
                .collect(),
            cut,
        ))
    }

    // ── DB-level metadata ───────────────────────────────────────────────────

    /// The resolver input proof recorded by the last complete source publication.
    pub fn get_repo_resolver_inputs(&self, repo_uid: &str) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $k}) RETURN m.value")
            .map_err(|error| StoreError::Query(format!("prepare resolver input proof: {error}")))?;
        let key = format!("{}{repo_uid}", crate::write::REPO_RESOLVER_INPUTS_PREFIX);
        let mut rows = conn
            .execute(&mut statement, vec![("k", Value::String(key))])
            .map_err(|error| StoreError::Query(format!("read resolver input proof: {error}")))?;
        rows.next().map(|row| extract_string(&row, 0)).transpose()
    }

    /// Shared Git excludes covered by the last committed source inventory.
    pub fn get_repo_shared_git_exclude(
        &self,
        repo_uid: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $k}) RETURN m.value")
            .map_err(|error| {
                StoreError::Query(format!("prepare shared Git exclude proof: {error}"))
            })?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![(
                    "k",
                    Value::String(format!("repo-shared-git-exclude-v1:{repo_uid}")),
                )],
            )
            .map_err(|error| {
                StoreError::Query(format!("read shared Git exclude proof: {error}"))
            })?;
        rows.next().map(|row| extract_string(&row, 0)).transpose()
    }

    /// Eligibility policy used by the last successfully published repository
    /// index. Missing metadata means an older index needs a full rebuild;
    /// query failures must never be interpreted as an unchanged policy.
    pub fn get_repo_index_policy(&self, repo_uid: &str) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $k}) RETURN m.value")
            .map_err(|error| StoreError::Query(format!("prepare repo index policy: {error}")))?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![("k", Value::String(format!("repo-index-policy:{repo_uid}")))],
            )
            .map_err(|error| StoreError::Query(format!("read repo index policy: {error}")))?;
        let Some(row) = rows.next() else {
            return Ok(None);
        };
        let fingerprint = extract_string(&row, 0)?;
        if fingerprint.is_empty() {
            return Err(StoreError::Query(
                "stored repo index policy is empty".into(),
            ));
        }
        Ok(Some(fingerprint))
    }

    /// Read a directory-index provenance record; absence is legacy/unverified.
    pub fn get_repo_directory_provenance(
        &self,
        repo_uid: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.conn()?;
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $k}) RETURN m.value")
            .map_err(|e| StoreError::Query(format!("prepare directory provenance: {e}")))?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![(
                    "k",
                    Value::String(format!("repo-directory-provenance-v1:{repo_uid}")),
                )],
            )
            .map_err(|e| StoreError::Query(format!("read directory provenance: {e}")))?;
        rows.next().map(|row| extract_string(&row, 0)).transpose()
    }

    /// Read the stored embedding metadata (model ID and dimension).
    ///
    /// Returns `Some((model_id, dimension))` when a valid record has been
    /// written by [`GraphStore::set_embedding_metadata`], or `None` only when
    /// the query completed successfully and no `"embedding"` row exists.
    /// Prepare/execute/extract/decode/validation failures are errors: callers
    /// must never confuse unreadable identity with a fresh semantic space.
    pub fn get_embedding_metadata(&self) -> Result<Option<(String, u32)>, StoreError> {
        let conn = self.conn()?;
        let q = "MATCH (m:Meta {key: $k}) RETURN m.value";
        let mut stmt = conn.prepare(q).map_err(|error| {
            StoreError::Query(format!("prepare embedding metadata read: {error}"))
        })?;
        let mut result = conn
            .execute(
                &mut stmt,
                vec![("k", Value::String("embedding".to_string()))],
            )
            .map_err(|error| {
                StoreError::Query(format!("execute embedding metadata read: {error}"))
            })?;
        let row = match result.next() {
            Some(r) => r,
            None => return Ok(None),
        };
        let value = extract_string(&row, 0)?;
        if value.is_empty() {
            return Err(StoreError::Query(
                "validate embedding metadata: stored value is empty".to_string(),
            ));
        }
        // Parse the JSON value stored by set_embedding_metadata.
        // Expected format: {"model_id":"<id>","dimension":<n>}
        let parsed: serde_json::Value = serde_json::from_str(&value)
            .map_err(|e| StoreError::Query(format!("parse embedding metadata: {e}")))?;
        let model_id = parsed
            .get("model_id")
            .and_then(|v| v.as_str())
            .filter(|model_id| !model_id.trim().is_empty())
            .ok_or_else(|| {
                StoreError::Query(
                    "validate embedding metadata: model_id is missing or empty".to_string(),
                )
            })?
            .to_string();
        let dimension_u64 = parsed
            .get("dimension")
            .or_else(|| parsed.get("produced_dimension"))
            .and_then(|v| v.as_u64())
            .filter(|dimension| *dimension > 0)
            .ok_or_else(|| {
                StoreError::Query(
                    "validate embedding metadata: dimension is missing, zero, or invalid"
                        .to_string(),
                )
            })?;
        let dimension = u32::try_from(dimension_u64).map_err(|_| {
            StoreError::Query(format!(
                "validate embedding metadata: dimension {dimension_u64} exceeds u32"
            ))
        })?;
        Ok(Some((model_id, dimension)))
    }

    /// Read the complete v2 semantic-space contract. Legacy model/dimension
    /// metadata deliberately returns `None`: it cannot prove tokenizer,
    /// revision, pooling, or normalization compatibility.
    pub fn get_embedding_pipeline(
        &self,
    ) -> Result<Option<nestweaver_schema::EmbeddingPipelineV2>, StoreError> {
        let conn = self.conn()?;
        let mut statement = conn
            .prepare("MATCH (m:Meta {key: $k}) RETURN m.value")
            .map_err(|error| {
                StoreError::Query(format!("prepare embedding pipeline read: {error}"))
            })?;
        let mut rows = conn
            .execute(
                &mut statement,
                vec![("k", Value::String("embedding".to_string()))],
            )
            .map_err(|error| {
                StoreError::Query(format!("execute embedding pipeline read: {error}"))
            })?;
        let Some(row) = rows.next() else {
            return Ok(None);
        };
        let encoded = extract_string(&row, 0)?;
        let value: serde_json::Value = serde_json::from_str(&encoded)
            .map_err(|error| StoreError::Query(format!("parse embedding metadata: {error}")))?;
        if value.get("schema_version").is_none() {
            return Ok(None);
        }
        let pipeline: nestweaver_schema::EmbeddingPipelineV2 = serde_json::from_value(value)
            .map_err(|error| StoreError::Query(format!("parse embedding pipeline v2: {error}")))?;
        pipeline.validate().map_err(|error| {
            StoreError::Query(format!("validate embedding pipeline v2: {error}"))
        })?;
        Ok(Some(pipeline))
    }

    /// Repos whose last contract derivation failed, sorted by UID.
    ///
    /// `repo_uid` scopes the answer to a single repo (the drift analysis is
    /// optionally repo-filtered); `None` reports every degraded repo in the DB.
    ///
    /// Reads explicit failure and v2 migration-debt markers. An indexed legacy
    /// database without the v2 generation marker is conservatively degraded
    /// for every repository until each scoped derivation has published.
    pub fn contract_derivation_failures(
        &self,
        repo_uid: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.conn()?;
        let indexed_repos = || -> Result<Vec<String>, StoreError> {
            let rows = conn
                .query("MATCH (r:Repo) RETURN r.uid")
                .map_err(|error| StoreError::Query(format!("list contract-debt repos: {error}")))?;
            rows.map(|row| extract_string(&row, 0)).collect()
        };
        // The Meta table holds a handful of singleton rows, so scanning it and
        // filtering the prefix in Rust avoids depending on a string-predicate
        // dialect for a set this small.
        let mut stmt = match conn.prepare("MATCH (m:Meta) RETURN m.key, m.value") {
            Ok(s) => s,
            // An indexed pre-v2 database with no Meta table owes derivation for
            // every repo; fall through to the generation-debt expansion below.
            Err(_) => {
                let mut repos: Vec<String> = indexed_repos()?
                    .into_iter()
                    .filter(|uid| repo_uid.is_none_or(|want| want == uid))
                    .collect();
                repos.sort();
                return Ok(repos);
            }
        };
        let result = match conn.execute(&mut stmt, vec![]) {
            Ok(r) => r,
            Err(_) => {
                let mut repos: Vec<String> = indexed_repos()?
                    .into_iter()
                    .filter(|uid| repo_uid.is_none_or(|want| want == uid))
                    .collect();
                repos.sort();
                return Ok(repos);
            }
        };
        let failure_prefix = crate::write::CONTRACT_DERIVATION_FAILED_PREFIX;
        let debt_prefix = crate::write::CONTRACT_DERIVATION_DEBT_PREFIX;
        let indexed_repos = indexed_repos()?
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let mut generation = None;
        let mut out = std::collections::BTreeSet::new();
        for row in result {
            let Ok(key) = extract_string(&row, 0) else {
                continue;
            };
            if key == crate::write::CONTRACT_DERIVATION_GENERATION_KEY {
                generation = extract_string(&row, 1).ok();
                continue;
            }
            let uid = key
                .strip_prefix(failure_prefix)
                .or_else(|| key.strip_prefix(debt_prefix));
            let Some(uid) = uid else { continue };
            // Failure/debt markers may outlive a removed Repo on databases
            // written by older versions. They must not make a nonexistent
            // repository permanently degrade database-wide contract status.
            if !indexed_repos.contains(uid) {
                continue;
            }
            if repo_uid.is_some_and(|want| want != uid) {
                continue;
            }
            out.insert(uid.to_string());
        }
        if generation.as_deref() != Some(crate::write::CONTRACT_DERIVATION_GENERATION) {
            for uid in indexed_repos {
                if repo_uid.is_none_or(|want| want == uid) {
                    out.insert(uid);
                }
            }
        }
        Ok(out.into_iter().collect())
    }
}

#[cfg(test)]
mod entry_kind_tests {
    use super::*;

    /// nw-113: every entry kind survives the string round trip the store uses.
    #[test]
    fn every_entry_point_kind_round_trips_through_its_stored_string() {
        use nestweaver_schema::EntryPointKind as K;
        for kind in [
            K::Main,
            K::HttpHandler,
            K::EventListener,
            K::TestEntry,
            K::LambdaHandler,
            K::CronJob,
            K::CliCommand,
            K::ModuleInit,
        ] {
            assert_eq!(parse_entry_point_kind(&kind.to_string()), Some(kind));
        }
    }
}

#[cfg(test)]
mod corruption_canary_tests {
    use super::*;

    #[test]
    fn nul_byte_is_flagged_corrupt() {
        assert!(string_is_corrupt("bad\0name"));
        assert!(string_is_corrupt("\0\0\0\0"));
        // The real observed garbage-prefix pattern contained a NUL.
        assert!(string_is_corrupt("\u{2}S\u{0}\u{19}y_on_empty_is_noop"));
    }

    #[test]
    fn legitimate_strings_are_not_flagged() {
        // Identifiers.
        assert!(!string_is_corrupt("analyze_blast_radius"));
        assert!(!string_is_corrupt("sym:repo:c37ccf01:abc:def:42"));
        assert!(!string_is_corrupt("crates/nestweaver-store/src/read.rs"));
        // Free text that legitimately contains tabs, newlines, CR, and Unicode
        // — must NOT be flagged (the false-positive trap; Google SRE Ch. 26).
        assert!(!string_is_corrupt(
            "# Heading\n\n- a bullet\twith a tab\r\nand an em-dash — plus ✓ and 日本語"
        ));
        assert!(!string_is_corrupt("fn foo(a: i32) -> i32 {\n    a + 1\n}"));
    }

    #[test]
    fn extract_string_errors_on_nul_never_returns_it() {
        let row = vec![
            Value::String("good".into()),
            Value::String("bad\0val".into()),
        ];
        assert_eq!(extract_string(&row, 0).unwrap(), "good");
        match extract_string(&row, 1) {
            Err(StoreError::CorruptValue { column, .. }) => assert_eq!(column, 1),
            other => panic!("expected CorruptValue, got {other:?}"),
        }
    }

    #[test]
    fn extract_opt_string_errors_on_nul() {
        let row = vec![Value::String("x\0y".into())];
        assert!(matches!(
            extract_opt_string(&row, 0),
            Err(StoreError::CorruptValue { .. })
        ));
    }
}

#[cfg(test)]
mod tag_listing_tests {
    //! nw-988: listing a tag's notes is a direct query by tag.
    use super::*;
    use nestweaver_schema::{Note, NoteKind, Section, Tag, Vault};

    const VAULT: &str = "vlt:tags";
    const TAG: &str = "tag:vlt:tags:alpha";

    fn note(i: usize) -> Note {
        Note {
            uid: format!("note:{VAULT}:{i:05}"),
            vault_uid: VAULT.to_string(),
            file_path: format!("n{i:05}.md"),
            title: format!("Note {i:05}"),
            note_kind: NoteKind::General,
            word_count: 10,
            content_hash: format!("h{i:05}"),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        }
    }

    fn section(i: usize) -> Section {
        Section {
            uid: format!("sec:{VAULT}:{i:05}"),
            note_uid: format!("note:{VAULT}:{i:05}"),
            heading_uid: None,
            start_line: 1,
            end_line: 2,
            text_hash: format!("t{i:05}"),
            text_content: "body".to_string(),
            word_count: 1,
            pagerank_score: None,
        }
    }

    fn note_uid(i: usize) -> String {
        format!("note:{VAULT}:{i:05}")
    }

    /// Notes `0..total`, a section on each, and the tag `alpha` on the notes
    /// in `direct` (note-level) and on the sections of the notes in `inline`.
    fn store_with_tag(
        total: usize,
        direct: std::ops::Range<usize>,
        inline: std::ops::Range<usize>,
    ) -> GraphStore {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_vault(&Vault {
                uid: VAULT.to_string(),
                name: "tags".to_string(),
                root_path: "/tmp/tags".to_string(),
                instance_id: "local".to_string(),
            })
            .unwrap();
        let notes: Vec<Note> = (0..total).map(note).collect();
        store.batch_insert_notes(&notes).unwrap();
        let sections: Vec<Section> = (0..total).map(section).collect();
        store.batch_insert_sections(&sections).unwrap();
        let uids: Vec<(String, String)> = (0..total)
            .map(|i| (note_uid(i), format!("sec:{VAULT}:{i:05}")))
            .collect();
        let edges: Vec<(&str, &str)> = uids.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect();
        store.batch_insert_note_section_edges(&edges).unwrap();
        store
            .insert_tag(&Tag {
                uid: TAG.to_string(),
                vault_uid: VAULT.to_string(),
                name: "alpha".to_string(),
            })
            .unwrap();
        let direct_edges: Vec<(&str, &str)> = direct.map(|i| (uids[i].0.as_str(), TAG)).collect();
        store.batch_insert_note_tag_edges(&direct_edges).unwrap();
        let inline_edges: Vec<(&str, &str)> = inline.map(|i| (uids[i].1.as_str(), TAG)).collect();
        store.batch_insert_section_tag_edges(&inline_edges).unwrap();
        store
    }

    fn page_through(store: &GraphStore, limit: usize) -> Vec<String> {
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..400 {
            let page = store
                .list_notes_for_tag_after(TAG, after.as_deref(), limit)
                .unwrap();
            seen.extend(page.notes.iter().map(|n| n.uid.clone()));
            match page.next_after {
                Some(next) => after = Some(next),
                None => return seen,
            }
        }
        panic!("paging did not reach the end");
    }

    /// nw-1139: a tagged section whose note row is absent must not take a
    /// slot in the page, nor end paging early.
    #[test]
    fn a_dangling_tagged_section_does_not_shorten_or_end_the_page() {
        let limit = 5;
        let store = store_with_tag(limit + 3, 0..0, 0..limit + 3);
        let dangling = Section {
            uid: format!("sec:{VAULT}:dangling"),
            note_uid: format!("note:{VAULT}:0000"),
            ..section(0)
        };
        store
            .batch_insert_sections(std::slice::from_ref(&dangling))
            .unwrap();
        store
            .batch_insert_section_tag_edges(&[(dangling.uid.as_str(), TAG)])
            .unwrap();

        let first = store.list_notes_for_tag_after(TAG, None, limit).unwrap();
        assert_eq!(
            first.notes.len(),
            limit,
            "the dangling carrier takes no slot"
        );
        assert!(first.next_after.is_some(), "more notes remain");
        let second = store
            .list_notes_for_tag_after(TAG, first.next_after.as_deref(), limit)
            .unwrap();
        assert_eq!(second.notes.len(), 3);
        assert!(second.next_after.is_none());
    }

    /// nw-1139: a tag with exactly `limit` notes has no next page.
    #[test]
    fn a_tag_with_exactly_limit_notes_offers_no_next_page() {
        let limit = 5;
        let store = store_with_tag(limit, 0..limit, 0..0);
        let page = store.list_notes_for_tag_after(TAG, None, limit).unwrap();
        assert_eq!(page.notes.len(), limit);
        assert!(page.next_after.is_none(), "no empty final page is offered");

        let store = store_with_tag(limit, 0..0, 0..limit);
        let page = store.list_notes_for_tag_after(TAG, None, limit).unwrap();
        assert_eq!(page.notes.len(), limit);
        assert!(page.next_after.is_none());
    }

    #[test]
    fn a_tag_on_1200_notes_is_listed_completely_across_pages_without_duplicates() {
        // 0..700 tagged directly, 500..1200 tagged only through a section
        // (500..700 carry both: they must appear once). 100 untagged notes.
        let store = store_with_tag(1300, 0..700, 500..1200);
        let seen = page_through(&store, 500);
        let expected: Vec<String> = (0..1200).map(note_uid).collect();
        assert_eq!(seen.len(), 1200, "every tagged note, once");
        assert_eq!(seen, expected, "uid order, no duplicate, no untagged note");
        assert_eq!(store.count_notes_for_tag(TAG).unwrap(), 1200);
    }

    /// A page boundary that falls inside the overlap of the two lists (notes
    /// tagged both directly and through a section) must neither skip nor
    /// repeat a note, whichever page size is used.
    #[test]
    fn page_boundaries_inside_the_overlap_of_direct_and_section_tags_skip_and_repeat_nothing() {
        // 0..200 direct, 100..300 through a section: 100..200 carry both.
        let store = store_with_tag(320, 0..200, 100..300);
        let expected: Vec<String> = (0..300).map(note_uid).collect();
        for limit in [1, 7, 50, 75, 100, 101, 150, 199, 200, 299, 300, 301] {
            assert_eq!(
                page_through(&store, limit),
                expected,
                "page size {limit}: every note once, in uid order"
            );
        }
        assert_eq!(store.count_notes_for_tag(TAG).unwrap(), 300);
    }

    /// A tagged section whose note row is absent (a stale or dangling
    /// `note_uid`) can never be listed, so it must not be counted either:
    /// the total must equal what paging returns.
    #[test]
    fn a_tagged_section_whose_note_is_absent_is_neither_listed_nor_counted() {
        let store = store_with_tag(10, 0..2, 5..6);
        let orphan = Section {
            uid: format!("sec:{VAULT}:orphan"),
            note_uid: format!("note:{VAULT}:gone"),
            heading_uid: None,
            start_line: 1,
            end_line: 2,
            text_hash: "torphan".to_string(),
            text_content: "body".to_string(),
            word_count: 1,
            pagerank_score: None,
        };
        store
            .batch_insert_sections(std::slice::from_ref(&orphan))
            .unwrap();
        store
            .batch_insert_section_tag_edges(&[(orphan.uid.as_str(), TAG)])
            .unwrap();
        let listed = page_through(&store, 100);
        assert_eq!(listed, vec![note_uid(0), note_uid(1), note_uid(5)]);
        assert_eq!(
            store.count_notes_for_tag(TAG).unwrap(),
            listed.len(),
            "the total counts exactly the notes the listing returns"
        );
    }

    #[test]
    fn a_note_tagged_only_at_section_level_appears_once_and_an_unknown_tag_lists_nothing() {
        let store = store_with_tag(10, 0..0, 3..4);
        let page = store.list_notes_for_tag_after(TAG, None, 100).unwrap();
        assert_eq!(
            page.notes
                .iter()
                .map(|n| n.uid.as_str())
                .collect::<Vec<_>>(),
            vec![note_uid(3)]
        );
        assert!(page.next_after.is_none());
        assert!(
            store
                .list_notes_for_tag_after("tag:vlt:tags:nope", None, 100)
                .unwrap()
                .notes
                .is_empty()
        );
        assert_eq!(store.count_notes_for_tag("tag:vlt:tags:nope").unwrap(), 0);
    }

    /// Performance guard (nw-988). The listing must cost what the tag carries,
    /// not what the tagged notes link to: 5 tagged notes, each linked to 200
    /// untagged ones. The rows the two queries produce are counted, which is
    /// deterministic, unlike a wall-clock bound.
    #[test]
    fn listing_touches_only_the_notes_carrying_the_tag_never_their_links() {
        let tagged = 5usize;
        let linked_each = 200usize;
        let total = tagged + tagged * linked_each + 20;
        let store = store_with_tag(total, 0..tagged, 0..0);
        // Wikilink from every section of a tagged note to many OTHER notes.
        let mut links: Vec<(String, String)> = Vec::new();
        for t in 0..tagged {
            for k in 0..linked_each {
                links.push((
                    format!("sec:{VAULT}:{t:05}"),
                    note_uid(tagged + t * linked_each + k),
                ));
            }
        }
        let link_edges: Vec<(&str, &str, f32, &str, &str)> = links
            .iter()
            .map(|(s, n)| (s.as_str(), n.as_str(), 1.0f32, "x", "x"))
            .collect();
        store
            .batch_insert_wikilink_to_note_edges(&link_edges)
            .unwrap();

        let (page, rows_scanned) = store.tagged_notes_page(TAG, None, 500).unwrap();
        assert_eq!(page.notes.len(), tagged);
        assert_eq!(
            rows_scanned,
            tagged,
            "the queries may read only the {tagged} tagged notes, not the {} they link to",
            tagged * linked_each
        );
        assert_eq!(store.count_notes_for_tag(TAG).unwrap(), tagged);
        assert!(
            page.notes
                .iter()
                .all(|n| n.uid.as_str() < note_uid(tagged).as_str()),
            "a linked untagged note is never listed"
        );
    }
}

#[cfg(test)]
mod repo_has_content_tests {
    use super::*;
    use nestweaver_schema::{File, Note, NoteKind, Vault};

    fn make_repo(uid: &str, url: &str, sha: &str) -> Repo {
        Repo {
            uid: uid.to_string(),
            url: url.to_string(),
            indexed_sha: sha.to_string(),
            staleness_commits_behind: 0,
            instance_id: "test".to_string(),
            name: None,
            root_path: None,
        }
    }

    fn insert_code_file(store: &GraphStore, repo_uid: &str, path: &str) {
        store
            .insert_file(&File {
                uid: format!("file:{repo_uid}:{path}"),
                path: path.to_string(),
                repo_uid: repo_uid.to_string(),
                content_hash: "h".to_string(),
            })
            .unwrap();
    }

    fn insert_vault_with_note(store: &GraphStore, vault_uid: &str, name: &str) {
        store
            .upsert_vault(&Vault {
                uid: vault_uid.to_string(),
                name: name.to_string(),
                root_path: format!("/bare/{name}"),
                instance_id: "test".to_string(),
            })
            .unwrap();
        let n_uid = format!("note:{vault_uid}:a");
        store
            .insert_note(&Note {
                uid: n_uid.clone(),
                vault_uid: vault_uid.to_string(),
                file_path: "a.md".to_string(),
                title: "A".to_string(),
                note_kind: NoteKind::General,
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
        store.insert_vault_note_edge(vault_uid, &n_uid).unwrap();
    }

    #[test]
    fn empty_repo_has_no_content() {
        let store = GraphStore::in_memory().unwrap();
        let repo = make_repo("repo:r", "https://example.com/r", "abc");
        assert!(!store.repo_has_content(&repo).unwrap());
    }

    #[test]
    fn code_repo_with_file_but_zero_symbols_has_content() {
        let store = GraphStore::in_memory().unwrap();
        insert_code_file(&store, "repo:r", "src/empty.js");
        // A repo whose parsed files yielded no symbols is still healthy:
        // File nodes are written for every parsed file.
        assert!(
            store
                .repo_has_content(&make_repo("repo:r", "https://example.com/r", "abc"))
                .unwrap()
        );
        // Per-repo scoping: another repo's files must not satisfy the probe.
        assert!(
            !store
                .repo_has_content(&make_repo("repo:other", "https://example.com/other", "abc"))
                .unwrap()
        );
    }

    #[test]
    fn server_vault_repo_has_content_via_vault_name_match() {
        let store = GraphStore::in_memory().unwrap();
        // Server-mode vault: Repo.url == Vault.name (both the job's repo URL).
        insert_vault_with_note(&store, "vlt:test:1", "https://example.com/notes");
        assert!(
            store
                .repo_has_content(&make_repo("repo:vault", "https://example.com/notes", "abc"))
                .unwrap()
        );
        // The Repo row stores the trimmed URL while Vault.name may keep the
        // trailing slash — both spellings must match.
        insert_vault_with_note(&store, "vlt:test:2", "https://example.com/slash/");
        assert!(
            store
                .repo_has_content(&make_repo(
                    "repo:slash",
                    "https://example.com/slash/",
                    "abc"
                ))
                .unwrap()
        );
        // A different repo url must not match the vault.
        assert!(
            !store
                .repo_has_content(&make_repo("repo:other", "https://example.com/other", "abc"))
                .unwrap()
        );
    }

    #[test]
    fn index_incomplete_requires_sha_and_no_content() {
        let store = GraphStore::in_memory().unwrap();
        // No SHA yet → not "incomplete" (nothing committed to contradict).
        assert!(
            !store
                .repo_index_incomplete(&make_repo("repo:r", "https://example.com/r", ""))
                .unwrap()
        );
        // SHA committed, no content, no eligibility policy → interrupted.
        assert!(
            store
                .repo_index_incomplete(&make_repo("repo:r", "https://example.com/r", "abc"))
                .unwrap()
        );
        assert!(
            !store
                .repo_index_empty_complete(&make_repo("repo:r", "https://example.com/r", "abc"))
                .unwrap()
        );
        // SHA committed, no content, eligibility recorded → finished empty.
        store
            .set_repo_index_policy("repo:empty-ok", "eligibility-v1:none")
            .unwrap();
        let empty_ok = make_repo("repo:empty-ok", "https://example.com/empty-ok", "abc");
        assert!(!store.repo_index_incomplete(&empty_ok).unwrap());
        assert!(store.repo_index_empty_complete(&empty_ok).unwrap());
        // SHA committed and content landed → complete, even without policy.
        insert_code_file(&store, "repo:r", "src/a.js");
        assert!(
            !store
                .repo_index_incomplete(&make_repo("repo:r", "https://example.com/r", "abc"))
                .unwrap()
        );
        assert!(
            !store
                .repo_index_empty_complete(&make_repo("repo:r", "https://example.com/r", "abc"))
                .unwrap()
        );
    }
}

#[cfg(test)]
mod corrupt_row_tolerance_tests {
    use super::*;

    fn section(uid: &str, text: &str) -> Section {
        Section {
            uid: uid.to_string(),
            note_uid: "note:n".to_string(),
            heading_uid: None,
            start_line: 1,
            end_line: 2,
            text_hash: "h".to_string(),
            text_content: text.to_string(),
            word_count: 1,
            pagerank_score: None,
        }
    }

    fn note(uid: &str, title: &str) -> Note {
        Note {
            uid: uid.to_string(),
            vault_uid: "vault:v".to_string(),
            file_path: format!("{uid}.md"),
            title: title.to_string(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: "h".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        }
    }

    fn heading(uid: &str, text: &str) -> Heading {
        Heading {
            uid: uid.to_string(),
            note_uid: "note:clean".to_string(),
            level: 1,
            text: text.to_string(),
            slug: "s".to_string(),
            start_line: 1,
            end_line: 1,
            content_hash: "h".to_string(),
            embedding: None,
        }
    }

    fn symbol(uid: &str, signature: &str) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: "s".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:r".to_string(),
            file_path: "a.rs".to_string(),
            start_line: 1,
            end_line: 2,
            signature: signature.to_string(),
            summary: None,
            content_hash: "h".to_string(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    /// nw-335: a graph that ALREADY holds a NUL must stay readable without a
    /// re-parse. `list_all_sections` collected into `Result<Vec<_>, _>`, which
    /// short-circuits, so one unreadable row emptied the whole vector -- and
    /// both global derived-index builds (Tantivy BM25 at
    /// `tantivy_index.rs:1243`, the regex trigram corpus at `regex.rs:799`)
    /// consume exactly that vector. One poisoned note therefore took search
    /// brain-wide to `docs=0` while `brain status` still reported health.
    ///
    /// This is `traverse.rs:1089`'s precedent applied to the scan side: skip
    /// the row, say so, keep the corpus.
    #[test]
    fn one_corrupt_row_degrades_the_scan_instead_of_emptying_it() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_section(&section("sec:clean", "loadbearing text"))
            .unwrap();
        store
            .insert_section(&section("sec:dirty", "before\u{0}after"))
            .unwrap();

        let sections = store
            .list_all_sections()
            .expect("nw-335: one corrupt row must not fail the whole section scan");
        assert!(
            sections.iter().any(|s| s.uid == "sec:clean"),
            "the clean row must survive its neighbour's NUL: {sections:?}"
        );
        assert!(
            !sections.iter().any(|s| s.uid == "sec:dirty"),
            "the corrupt row is DROPPED, not silently repaired -- the canary is \
             still a #678 detector on a graph the reader did not write"
        );
    }

    /// nw-335, the "where else" half: the same short-circuit sits under EVERY
    /// whole-corpus scan the global index builds walk, not just sections.
    /// `write_full_corpus_with_fields` reads notes, headings and sections; the
    /// trigram corpus additionally reads symbols. A fix scoped to
    /// `list_all_sections` would leave three identical cliffs standing.
    #[test]
    fn every_whole_corpus_scan_tolerates_a_corrupt_row() {
        let store = GraphStore::in_memory().unwrap();

        store.insert_note(&note("note:clean", "Clean")).unwrap();
        store
            .insert_note(&note("note:dirty", "Ti\u{0}tle"))
            .unwrap();
        let notes = store.list_notes(None).expect("nw-335: notes scan degrades");
        assert!(notes.iter().any(|n| n.uid == "note:clean"));
        assert!(!notes.iter().any(|n| n.uid == "note:dirty"));

        store.insert_heading(&heading("h:clean", "Clean")).unwrap();
        store
            .insert_heading(&heading("h:dirty", "He\u{0}ad"))
            .unwrap();
        let headings = store
            .list_all_headings()
            .expect("nw-335: headings scan degrades");
        assert!(headings.iter().any(|h| h.uid == "h:clean"));
        assert!(!headings.iter().any(|h| h.uid == "h:dirty"));

        store
            .insert_symbol(&symbol("sym:clean", "fn ok()"))
            .unwrap();
        store
            .insert_symbol(&symbol("sym:dirty", "fn b\u{0}ad()"))
            .unwrap();
        let symbols = store
            .list_all_symbols()
            .expect("nw-335: symbols scan degrades");
        assert!(symbols.iter().any(|s| s.uid == "sym:clean"));
        assert!(!symbols.iter().any(|s| s.uid == "sym:dirty"));
    }

    /// nw-335 tolerance made the scans survive a corrupt row; it disclosed the
    /// skip only via `tracing::warn!`, which no caller can read. A caller that
    /// claims completeness ("N of M symbols") or safety ("these are the tests
    /// to run") therefore stated it over a corpus it did not know was partial
    /// — nw-324's exact failure mode. Every tolerant scan must hand the caller
    /// a VALUE it can branch on.
    #[test]
    fn every_tolerant_scan_hands_the_caller_an_observable_integrity() {
        let store = GraphStore::in_memory().unwrap();

        store.insert_note(&note("note:clean", "Clean")).unwrap();
        store
            .insert_note(&note("note:dirty", "Ti\u{0}tle"))
            .unwrap();
        store.insert_heading(&heading("h:clean", "Clean")).unwrap();
        store
            .insert_heading(&heading("h:dirty", "He\u{0}ad"))
            .unwrap();
        store
            .insert_section(&section("sec:clean", "loadbearing text"))
            .unwrap();
        store
            .insert_section(&section("sec:dirty", "before\u{0}after"))
            .unwrap();
        store
            .insert_symbol(&symbol("sym:clean", "fn ok()"))
            .unwrap();
        store
            .insert_symbol(&symbol("sym:dirty", "fn b\u{0}ad()"))
            .unwrap();

        let scans: Vec<(&str, ScanIntegrity)> = vec![
            (
                "list_notes",
                store.list_notes_with_integrity(None).unwrap().1,
            ),
            (
                "list_all_headings",
                store.list_all_headings_with_integrity().unwrap().1,
            ),
            (
                "list_all_sections",
                store.list_all_sections_with_integrity().unwrap().1,
            ),
            (
                "list_all_symbols",
                store.list_all_symbols_with_integrity().unwrap().1,
            ),
        ];

        for (what, integrity) in scans {
            assert_eq!(integrity.skipped_corrupt, 1, "{what} must COUNT the skip");
            assert_eq!(integrity.returned, 1, "{what} must keep the clean row");
            assert!(integrity.is_degraded(), "{what} must read as degraded");
            assert!(!integrity.is_complete(), "{what} is not complete");
            assert!(
                integrity
                    .disclosure()
                    .is_some_and(|d| d.contains("DEGRADED")),
                "{what} must offer the caller a disclosure string"
            );
        }
    }

    /// The other half of the same contract: a CLEAN scan must report itself
    /// complete, or a caller that degrades on `is_degraded()` would degrade
    /// always and the signal would be worthless.
    #[test]
    fn a_clean_scan_reports_itself_complete() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_symbol(&symbol("sym:clean", "fn ok()"))
            .unwrap();
        let (symbols, integrity) = store.list_all_symbols_with_integrity().unwrap();
        assert_eq!(symbols.len(), 1);
        assert!(integrity.is_complete());
        assert_eq!(integrity.skipped_corrupt, 0);
        assert_eq!(integrity.disclosure(), None);
    }

    /// nw-335: degrading is scoped to CORRUPTION. A genuine query defect -- a
    /// column that is not a String at all -- must still abort loudly, or the
    /// tolerance seam turns into a blanket `ok()` that hides real bugs.
    #[test]
    fn a_type_mismatch_still_aborts_the_scan() {
        let row = vec![Value::Int64(7)];
        assert!(matches!(
            collect_tolerating_corrupt(std::iter::once(extract_string(&row, 0)), "test"),
            Err(StoreError::Query(_))
        ));
    }
}

/// nw-366. `frontmatter_raw` is an additive column with no backfill, so every
/// note indexed by 8.0.0 reads back empty and BOTH regex collectors `continue`
/// past it. An upgrader who does not re-index keeps nw-298's exact symptom on a
/// binary that contains the fix — and nothing anywhere says so. These pin the
/// DISCLOSURE, which is the half that must exist whether or not a backfill
/// ever does.
#[cfg(test)]
mod frontmatter_backfill_tests {
    use super::*;

    fn note(uid: &str, title: &str) -> Note {
        Note {
            uid: uid.to_string(),
            vault_uid: "vault:v".to_string(),
            file_path: format!("{uid}.md"),
            title: title.to_string(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: "h".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        }
    }

    #[test]
    fn a_note_predating_frontmatter_indexing_is_counted_and_disclosed() {
        let store = GraphStore::in_memory().unwrap();

        // The pre-column row: parsed frontmatter present (8.0.0 wrote it), raw
        // empty (the column did not exist).
        let mut legacy = note("note:legacy", "Legacy");
        legacy.frontmatter = Some(r#"{"status":"open"}"#.to_string());
        legacy.frontmatter_raw = None;
        store.insert_note(&legacy).unwrap();

        // Written by THIS binary: both present. Must not be counted.
        let mut current = note("note:current", "Current");
        current.frontmatter = Some(r#"{"status":"open"}"#.to_string());
        current.frontmatter_raw = Some("status: open\n".to_string());
        store.insert_note(&current).unwrap();

        // No frontmatter at all: both empty. Must NOT be counted — otherwise
        // the disclosure fires on every plain note and means nothing.
        store.insert_note(&note("note:plain", "Plain")).unwrap();

        // Unparseable YAML: raw set, parsed map absent. The REVERSE pair, and
        // also not a deficit — the raw text is there and searchable.
        let mut unparseable = note("note:bad-yaml", "Bad YAML");
        unparseable.frontmatter = None;
        unparseable.frontmatter_raw = Some("status: [unclosed\n".to_string());
        store.insert_note(&unparseable).unwrap();

        assert_eq!(
            store
                .count_notes_predating_frontmatter_indexing(None)
                .unwrap(),
            1,
            "exactly the pre-column row is counted"
        );
        assert_eq!(
            store
                .count_notes_predating_frontmatter_indexing(Some("vault:v"))
                .unwrap(),
            1,
            "and the per-vault count agrees, because the remedy is per-vault"
        );
        assert_eq!(
            store
                .count_notes_predating_frontmatter_indexing(Some("vault:other"))
                .unwrap(),
            0,
            "a vault with no notes has no deficit"
        );
    }

    /// The symptom the count stands in for: the corpus-wide collector emits no
    /// Frontmatter candidate for the pre-column note, so `regex_search` cannot
    /// find text that IS in the file. This is nw-298's symptom surviving the
    /// fix for nw-298, which is the whole item.
    #[test]
    fn frontmatter_text_is_unreachable_on_a_pre_column_note() {
        let _latch_guard = crate::regex::LATCH_TEST_LOCK.lock().unwrap();
        let store = GraphStore::in_memory().unwrap();
        let mut legacy = note("note:legacy", "Legacy");
        legacy.frontmatter = Some(r#"{"status":"loadbearing"}"#.to_string());
        legacy.frontmatter_raw = None;
        store.insert_note(&legacy).unwrap();

        let hits = store
            .regex_search("loadbearing", None, None, Some(10), Some(5_000))
            .unwrap();
        assert!(
            hits.results.is_empty(),
            "precondition: the symptom is real — the text is unreachable"
        );
        assert_eq!(
            store
                .count_notes_predating_frontmatter_indexing(None)
                .unwrap(),
            1,
            "and the deficit that explains the empty result is COUNTABLE, \
             which is what makes the silence fixable"
        );
    }
    #[test]
    fn note_tag_sets_propagates_each_relationship_query_failure() {
        for relationship in ["NOTE_TAGGED_WITH", "SECTION_TAGGED_WITH"] {
            let store = GraphStore::in_memory().unwrap();
            store
                .conn()
                .unwrap()
                .query(&format!("DROP TABLE {relationship}"))
                .unwrap();
            let error = store.note_tag_sets().unwrap_err().to_string();
            assert!(error.contains("tag sets"), "{relationship}: {error}");
        }
    }
}

/// nw-470: `path_prefix`/`repos` on `list_project_symbol_uids_by_pagerank`
/// must restrict the candidate set BEFORE `ORDER BY ... LIMIT`, not after —
/// otherwise a restrictive scope on a large project is starved of candidates
/// it never saw (the seed-selection analogue of nw-378's render-cap fix).
#[cfg(test)]
mod project_symbol_pagerank_scope_tests {
    use super::*;

    fn scoped_symbol(uid: &str, repo_uid: &str, file_path: &str, pagerank: f64) -> Symbol {
        Symbol {
            uid: uid.to_string(),
            name: uid.to_string(),
            kind: SymbolKind::Function,
            repo_uid: repo_uid.to_string(),
            file_path: file_path.to_string(),
            start_line: 1,
            end_line: 1,
            signature: format!("fn {uid}()"),
            summary: None,
            content_hash: format!("hash-{uid}"),
            embedding: None,
            pagerank_score: Some(pagerank),
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        }
    }

    #[test]
    fn review_scoped_lexical_lookup_ignores_dirty_ranking_publication() {
        let temp = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&temp.path().join("graph.lbug")).unwrap();
        let mut row = scoped_symbol("sym:exact", "repo:scope", "src/exact.rs", 100.0);
        row.name = "exact".into();
        store.insert_symbol(&row).unwrap();
        // An active index publication must block ranked reads, while lexical
        // lookup depends only on the committed symbol population.
        std::fs::write(
            store.index_publication_marker_path().unwrap(),
            format!("{}:1", std::process::id()).as_bytes(),
        )
        .unwrap();
        assert!(store.index_publication_blocks_ranking());
        assert!(matches!(
            store.workspace_symbol_page(Some("repo:scope"), None, None, 1),
            Err(StoreError::RankingUnavailable)
        ));
        let (matches, total) = store
            .workspace_symbol_page(Some("repo:scope"), None, Some("exact"), 1)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(matches[0].uid, "sym:exact");
        assert!(
            store
                .workspace_symbol_page(Some("repo:other"), None, Some("exact"), 1)
                .unwrap()
                .0
                .is_empty()
        );
    }

    /// Fixture: a project with 120 high-PageRank symbols under `crates/a/`
    /// (repo A) and 30 low-PageRank symbols under `crates/b/src/` (repo B).
    /// Every "a" symbol outranks every "b" symbol, so the pre-nw-470
    /// unfiltered top-100 query returns 100 "a" UIDs and ZERO "b" UIDs —
    /// exactly the starvation this fix addresses.
    fn build_fixture() -> (GraphStore, Project, Vec<String>, Vec<String>) {
        let store = GraphStore::in_memory().unwrap();
        let project = Project {
            uid: "proj:test:fixture".to_string(),
            name: "Fixture".to_string(),
            summary: None,
            instance_id: "test".to_string(),
        };
        store.insert_project(&project).unwrap();

        let a_symbols: Vec<Symbol> = (0..120)
            .map(|i| {
                scoped_symbol(
                    &format!("sym:repo-a:{i:04}"),
                    "repo:a",
                    &format!("crates/a/file_{i}.rs"),
                    // Descending, all well above every "b" score below.
                    10_000.0 - i as f64,
                )
            })
            .collect();
        let b_symbols: Vec<Symbol> = (0..30)
            .map(|i| {
                scoped_symbol(
                    &format!("sym:repo-b:{i:04}"),
                    "repo:b",
                    &format!("crates/b/src/file_{i}.rs"),
                    1.0 + i as f64,
                )
            })
            .collect();

        let mut all_symbols = a_symbols.clone();
        all_symbols.extend(b_symbols.clone());
        store.batch_insert_symbols(&all_symbols).unwrap();

        let all_uids: Vec<String> = all_symbols.iter().map(|s| s.uid.clone()).collect();
        store
            .batch_insert_project_symbol_edges(&project.uid, &all_uids, 1.0)
            .unwrap();

        let a_uids: Vec<String> = a_symbols.iter().map(|s| s.uid.clone()).collect();
        let b_uids: Vec<String> = b_symbols.iter().map(|s| s.uid.clone()).collect();
        (store, project, a_uids, b_uids)
    }

    #[test]
    fn project_symbol_uids_by_pagerank_honours_path_prefix_and_repos() {
        let (store, project, a_uids, b_uids) = build_fixture();

        // 1. A path_prefix matching only the low-PageRank "b" group must
        //    still return ALL of it, even though every one of those UIDs
        //    would have been cut by an unfiltered top-100 (they're globally
        //    outranked by all 120 "a" symbols).
        let prefixed = store
            .list_project_symbol_uids_by_pagerank(&project.uid, 100, Some("crates/b/src/"), None)
            .unwrap();
        let prefixed_set: HashSet<String> = prefixed.into_iter().collect();
        let expected_b: HashSet<String> = b_uids.iter().cloned().collect();
        assert_eq!(
            prefixed_set, expected_b,
            "path_prefix must restrict the candidate set BEFORE the PageRank \
             LIMIT cut, not after — otherwise the low-PageRank prefix group \
             is starved of a candidate pool it never saw"
        );

        // Counterweight: None returns the same UIDs as the pre-nw-470
        // unfiltered query on this fixture (top 100 by PageRank, which is
        // exactly the 100 highest-scoring "a" symbols since every "a" score
        // outranks every "b" score). Compared as a SET, not an ordered Vec,
        // because floating PageRank ties are not part of this function's
        // contract.
        let unfiltered = store
            .list_project_symbol_uids_by_pagerank(&project.uid, 100, None, None)
            .unwrap();
        let unfiltered_set: HashSet<String> = unfiltered.into_iter().collect();
        let expected_top_100: HashSet<String> = a_uids.iter().take(100).cloned().collect();
        assert_eq!(
            unfiltered_set, expected_top_100,
            "the None path must return the same top-100-by-PageRank UIDs as \
             the pre-nw-470 unfiltered query on the same fixture"
        );

        // A prefix matching nothing returns empty, not an error and not a
        // fallback to the unfiltered set.
        let empty = store
            .list_project_symbol_uids_by_pagerank(
                &project.uid,
                100,
                Some("crates/nonexistent/"),
                None,
            )
            .unwrap();
        assert!(
            empty.is_empty(),
            "a path_prefix matching zero symbols must return an empty list"
        );

        // 2. repos: symbols live in two repos; repos=[B] returns only B's,
        //    none of A's, even though A's are all higher-PageRank.
        let repo_b_only = store
            .list_project_symbol_uids_by_pagerank(
                &project.uid,
                100,
                None,
                Some(&["repo:b".to_string()]),
            )
            .unwrap();
        let repo_b_set: HashSet<String> = repo_b_only.into_iter().collect();
        assert_eq!(
            repo_b_set, expected_b,
            "repos=[B] must return exactly B's members, restricted before \
             the PageRank LIMIT cut"
        );
        assert!(
            repo_b_set.is_disjoint(&a_uids.iter().cloned().collect()),
            "repos=[B] must never leak repo A's symbols"
        );

        // 3. repos: Some(&[]) — the "zero repos selected" contract, which
        //    is DISTINCT from `None` ("no repo restriction"). This mirrors
        //    the existing MCP-layer behavior for an explicit `"repos": []`
        //    argument: `resolve_repo_filter` resolves it to an empty
        //    `HashSet`, and `retain_nodes_in_repos` then keeps nothing
        //    against that empty set. It must match nothing here too, even
        //    though every symbol in the fixture technically has *some*
        //    `repo_uid` — an empty repos list selects zero of them, by
        //    construction, not by accident.
        let repo_scope_empty = store
            .list_project_symbol_uids_by_pagerank(&project.uid, 100, None, Some(&[]))
            .unwrap();
        assert!(
            repo_scope_empty.is_empty(),
            "repos: Some(&[]) must match NOTHING (mirrors the MCP-layer \
             'zero repos selected' contract), not fall back to 'unrestricted'; \
             got {repo_scope_empty:?}"
        );
    }

    /// nw-470 follow-up (code-quality review). `repos: Some(&[])` reaches
    /// the database as a real `s.repo_uid IN $repos` predicate bound to an
    /// empty `Value::List`. This function's `conn.execute` failure arm
    /// swallows ANY query error into `Ok(vec![])` (treating it as "table
    /// may not exist yet"), which means a naive test asserting only
    /// `list_project_symbol_uids_by_pagerank(..., Some(&[])) == Ok(vec![])`
    /// cannot distinguish "correctly matched zero rows" from "the empty-list
    /// bind was rejected by the engine and the error was silently eaten."
    /// This test calls the exact same query/param shape directly against a
    /// connection, bypassing that fallback, to prove the bind genuinely
    /// executes and returns real (empty) results rather than erroring.
    #[test]
    fn repos_empty_list_bind_genuinely_executes_rather_than_erroring() {
        let store = GraphStore::in_memory().unwrap();
        let conn = store.conn().unwrap();
        let q = "MATCH (s:Symbol) WHERE s.repo_uid IN $repos RETURN s.uid";
        let mut stmt = conn
            .prepare(q)
            .expect("prepare must succeed for this schema");
        let params = vec![("repos", Value::List(lbug::LogicalType::String, vec![]))];
        let result = conn.execute(&mut stmt, params);
        assert!(
            result.is_ok(),
            "binding an empty Value::List to `IN $repos` must execute, not \
             error — if this ever fails, list_project_symbol_uids_by_pagerank \
             must special-case Some(&[]) in Rust before building the query \
             instead of relying on the engine to accept an empty LIST bind: {result:?}"
        );
        assert_eq!(
            result.unwrap().collect::<Vec<_>>().len(),
            0,
            "an empty IN list must match zero rows, not error out to an \
             empty result via a different path"
        );
    }
}

#[cfg(test)]
mod repos_indexing_file_tests {
    use super::*;
    use nestweaver_schema::File;

    fn insert(store: &GraphStore, repo_uid: &str, path: &str) {
        store
            .insert_file(&File {
                uid: format!("file:{repo_uid}:{path}"),
                path: path.into(),
                repo_uid: repo_uid.into(),
                content_hash: "h".into(),
            })
            .unwrap();
    }

    #[test]
    fn repos_indexing_file_lists_exact_path_matches() {
        let store = GraphStore::in_memory().unwrap();
        insert(&store, "repo:b", "src/App.tsx");
        insert(&store, "repo:a", "src/App.tsx");
        insert(&store, "repo:c", "src/App.tsx.bak");
        assert_eq!(
            store.repos_indexing_file("src/App.tsx").unwrap(),
            vec!["repo:a".to_string(), "repo:b".to_string()]
        );
        assert!(store.repos_indexing_file(".env").unwrap().is_empty());
        // Exact match only: no prefix/suffix matching.
        assert!(store.repos_indexing_file("src/App").unwrap().is_empty());
    }
}

#[cfg(test)]
mod workspace_membership_error_tests {
    use super::*;

    #[test]
    fn workspace_note_page_tolerates_only_missing_project_membership() {
        let store = GraphStore::in_memory().unwrap();
        store
            .conn()
            .unwrap()
            .query("DROP TABLE PROJECT_INCLUDES_NOTE")
            .unwrap();
        let (notes, total) = store
            .workspace_note_page(Some("proj:legacy"), None, None, 10)
            .unwrap();
        assert!(notes.is_empty());
        assert_eq!(total, 0);
        assert!(
            store
                .project_note_vault_uids("proj:legacy")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn workspace_note_page_propagates_missing_note_schema() {
        let store = GraphStore::in_memory().unwrap();
        store
            .conn()
            .unwrap()
            .query("ALTER TABLE Note RENAME TO MissingNote")
            .unwrap();
        assert!(
            store
                .workspace_note_page(Some("proj:legacy"), None, None, 10)
                .is_err(),
            "a broken Note schema must not become an empty project"
        );
        assert!(store.project_note_vault_uids("proj:legacy").is_err());
    }

    #[test]
    fn project_symbol_membership_propagates_missing_symbol_schema() {
        let store = GraphStore::in_memory().unwrap();
        store
            .conn()
            .unwrap()
            .query("ALTER TABLE Symbol RENAME TO MissingSymbol")
            .unwrap();
        assert!(
            store.project_legacy_symbol_repos("proj:legacy").is_err(),
            "a broken Symbol schema must not become empty legacy membership"
        );
    }
}

#[cfg(test)]
mod modified_since_precision_tests {
    use super::*;

    #[test]
    fn same_second_precise_and_legacy_notes_include_parent_sections() {
        let store = GraphStore::in_memory().unwrap();
        for (uid, modified) in [
            ("note:old", Some("2023-11-14T22:13:19.999999999Z")),
            ("note:exact", Some("2023-11-14T22:13:20.000000000Z")),
            ("note:precise", Some("2023-11-14T22:13:20.123456789Z")),
            ("note:legacy", Some("2023-11-14T22:13:20Z")),
            ("note:unknown", None),
        ] {
            store
                .insert_note(&Note {
                    uid: uid.into(),
                    vault_uid: "vault:v".into(),
                    file_path: format!("{uid}.md"),
                    title: uid.into(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "h".into(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: modified.map(str::to_owned),
                    pagerank_score: None,
                    embedding: None,
                })
                .unwrap();
            store
                .insert_section(&Section {
                    uid: format!("section:{uid}"),
                    note_uid: uid.into(),
                    heading_uid: None,
                    start_line: 1,
                    end_line: 1,
                    text_hash: "h".into(),
                    text_content: "body".into(),
                    word_count: 1,
                    pagerank_score: None,
                })
                .unwrap();
        }
        let expected: std::collections::HashSet<_> = ["note:exact", "note:precise", "note:legacy"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        for boundary in ["2023-11-14T22:13:20Z", "2023-11-14T22:13:20.000000000Z"] {
            assert_eq!(
                store.list_note_uids_modified_since(boundary).unwrap(),
                expected
            );
            assert_eq!(
                store.list_section_uids_modified_since(boundary).unwrap(),
                expected
                    .iter()
                    .map(|uid| format!("section:{uid}"))
                    .collect()
            );
        }
    }
}

#[cfg(test)]
mod source_name_tests {
    use super::*;
    use nestweaver_schema::Vault;

    fn vault(name: &str) -> Vault {
        Vault {
            uid: "vlt:t:1".into(),
            name: name.into(),
            root_path: "/t".into(),
            instance_id: "t".into(),
        }
    }

    #[test]
    fn vault_writes_refuse_control_characters_before_writing() {
        let store = GraphStore::in_memory().unwrap();
        for name in ["\u{0}evil", "a\nb", "\u{1b}[31m"] {
            assert!(store.insert_vault(&vault(name)).is_err(), "{name:?}");
            assert!(store.upsert_vault(&vault(name)).is_err(), "{name:?}");
        }
        assert!(store.list_vaults(None).unwrap().is_empty());
    }

    #[test]
    fn a_stored_nul_name_is_listed_escaped_and_the_vault_stays_removable() {
        // A database poisoned before names were validated: write the row with
        // a raw query, bypassing the guarded writers.
        let store = GraphStore::in_memory().unwrap();
        {
            let conn = store.conn().unwrap();
            let mut stmt = conn
                .prepare(
                    "CREATE (:Vault {uid: $uid, name: $name, root_path: $rp, instance_id: $iid})",
                )
                .unwrap();
            conn.execute(
                &mut stmt,
                vec![
                    ("uid", Value::String("vlt:t:1".into())),
                    ("name", Value::String("\u{0}evil".into())),
                    ("rp", Value::String("/t".into())),
                    ("iid", Value::String("t".into())),
                ],
            )
            .unwrap();
        }
        let listed = store.list_vaults(None).expect("listing must not fail");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "\\u{0}evil");
        assert_eq!(store.lookup_vault("vlt:t:1").unwrap().name, "\\u{0}evil");
        store.delete_vault_cascade("vlt:t:1").unwrap();
        assert!(store.list_vaults(None).unwrap().is_empty());
    }
}
