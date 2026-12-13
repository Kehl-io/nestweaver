use std::collections::HashSet;
use std::io::Read as _;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use nestweaver_store::{SearchHit, TantivyIndex};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::indexed_file::IndexedFilePath;
use crate::error::ApiError;
use crate::routes::workspaces::{self, P1Provenance, WorkspaceKind};
use crate::state::AppState;

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn mention_snippet<'a>(content: &'a str, title_lower: &str) -> Option<&'a str> {
    // Match with str's contextual lowercasing (e.g. Greek final sigma).
    // Its only context-sensitive mapping changes the sigma, not its width,
    // so each source char's lowercase byte width still maps the match back.
    let lower_start = content.to_lowercase().find(title_lower)?;
    let lower_end = lower_start + title_lower.len();
    let mut lower_offset = 0;
    let mut original_start = None;
    for (offset, ch) in content.char_indices() {
        lower_offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        if lower_offset > lower_start {
            let start = *original_start.get_or_insert(offset);
            if lower_offset >= lower_end {
                // A match can cover part of an expanded lowercase char.
                // Include the whole original char, then add context.
                let end = offset + ch.len_utf8();
                let start = floor_char_boundary(content, start.saturating_sub(50));
                let end = ceil_char_boundary(content, end.saturating_add(50));
                return Some(&content[start..end]);
            }
        }
    }
    None
}

/// Indexed-vault counts snapshot; daemon runtime status is a separate surface.
pub async fn brain_status(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let vault_count = state.store.list_vaults(None)?.len();
    let note_count = state.store.count_notes()?;
    let heading_count = state.store.count_headings()?;
    let section_count = state.store.count_sections()?;
    let tag_count = state.store.count_tags()?;
    let wikilink_count = state.store.count_wikilink_edges()?;
    let cross_domain_count = state.store.count_references_code_edges()?;

    Ok(Json(json!({
        "vault_count": vault_count,
        "note_count": note_count,
        "heading_count": heading_count,
        "section_count": section_count,
        "tag_count": tag_count,
        "wikilink_count": wikilink_count,
        "cross_domain_count": cross_domain_count,
    }))
    .into_response())
}

/// nw-648: each vault carries its TRUE `note_count` (one aggregate query), so
/// the explorer can list every vault with its real size instead of counting
/// the rows of whatever page it happened to load.
pub async fn list_vaults(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let vaults = state.store.list_vaults(None)?;
    let counts = state.store.note_counts_by_vault()?;
    let rows = vaults
        .iter()
        .map(|vault| {
            let mut row = serde_json::to_value(vault)?;
            if let Some(object) = row.as_object_mut() {
                object.insert(
                    "note_count".to_string(),
                    json!(counts.get(&vault.uid).copied().unwrap_or(0)),
                );
            }
            Ok(row)
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    Ok(Json(rows).into_response())
}

pub async fn list_tags(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let tags = state.store.list_tags(None)?;
    let json = serde_json::to_value(&tags)?;
    Ok(Json(json).into_response())
}

/// Default `limit` for GET `/api/v1/brain/notes` when the query param is omitted.
/// Matches `/api/v1/symbols/top`. Callers that need a larger page must pass
/// `limit` (hard-capped at [`LIST_NOTES_LIMIT_MAX`]).
pub const LIST_NOTES_DEFAULT_LIMIT: usize = 20;
/// Hard cap on `limit` / effective page size for GET `/api/v1/brain/notes`.
pub const LIST_NOTES_LIMIT_MAX: usize = 1000;

/// Response header carrying how many notes match the request's filter, so a
/// caller holding one page can disclose or fetch the rest (nw-648). The body
/// stays a raw array, matching the sibling brain list routes.
pub const LIST_NOTES_TOTAL_HEADER: &str = "x-total-count";

/// Response header carrying the `after` cursor for the next page of a cursor
/// listing (any request without `offset`), form-urlencoded so any uid fits a
/// header. ABSENT means the listing reached the end.
///
/// nw-648 review: the store drops a corrupt row from a page, so a page one
/// row short is not the end of the vault — a caller that treated a short
/// page as "done" lost every later note. The cursor is computed from the
/// rows the scan reached, before any were dropped.
pub const LIST_NOTES_NEXT_AFTER_HEADER: &str = "x-next-after";

#[derive(Deserialize)]
pub struct ListNotesParams {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    /// nw-648: restrict to one vault uid. `vault_uid` is accepted too — both
    /// spellings were tried against the live UI, and both were silently
    /// ignored, returning the first vault's page.
    #[serde(alias = "vault_uid")]
    pub vault: Option<String>,
    /// nw-648: keyset cursor — return notes whose uid sorts after this one.
    /// Pages of any vault size reach the end, where `offset` stops at
    /// [`LIST_NOTES_LIMIT_MAX`]. Cannot be combined with `offset`.
    pub after: Option<String>,
    /// nw-988: restrict to the notes carrying this tag (its uid), directly or
    /// through a section. Pages by `after` like a vault listing.
    /// `X-Total-Count` is the tag's true note count, sent on the first page
    /// only; cursor pages (`after` set) omit it, so a "Load more" does not
    /// recount the tag. An unknown tag is 404.
    /// Cannot be combined with `offset`.
    pub tag: Option<String>,
}

/// `after` must be a note uid (`note:<vault uid>:<hash>`) of the listed
/// vault, or of some vault when no filter is given. A malformed cursor used
/// to be compared as a plain string: one sorting before every note silently
/// restarted at page 1, one sorting after every note returned an empty "end"
/// page, and a double-encoded cursor (`note%3A...`) did one or the other.
/// Existence is NOT required: a note deleted between two pages is still a
/// valid position to page on from.
fn validate_notes_cursor(after: &str, vault: Option<&str>) -> Result<(), ApiError> {
    let hash_is_valid = |hash: &str| {
        !hash.is_empty()
            && hash
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let valid = match after.strip_prefix("note:") {
        Some(rest) => match vault {
            Some(vault) => rest
                .strip_prefix(vault)
                .and_then(|tail| tail.strip_prefix(':'))
                .is_some_and(hash_is_valid),
            None => rest.rsplit_once(':').is_some_and(|(vault, hash)| {
                vault.starts_with("vlt:") && vault.len() > "vlt:".len() && hash_is_valid(hash)
            }),
        },
        None => false,
    };
    if valid {
        return Ok(());
    }
    Err(ApiError::bad_request(match vault {
        Some(vault) => format!(
            "`after` must be a note uid of vault '{vault}' (`note:{vault}:<hash>`), as sent \
             in the X-Next-After header (decode it once)"
        ),
        None => "`after` must be a note uid (`note:<vault uid>:<hash>`), as sent in the \
                 X-Next-After header (decode it once)"
            .to_string(),
    }))
}

pub async fn list_notes(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ListNotesParams>,
) -> Result<Response, ApiError> {
    let limit = params
        .limit
        .unwrap_or(LIST_NOTES_DEFAULT_LIMIT)
        .min(LIST_NOTES_LIMIT_MAX);
    let offset = params.offset.unwrap_or(0);
    // Raw JSON array, matching `/brain/vaults`, `/brain/tags`, and `/symbols/top`.
    // Offset is capped at LIST_NOTES_LIMIT_MAX so Cypher's LIMIT offset+limit
    // cannot reconstruct an unbounded scan via ?limit=1000&offset=N.
    //
    // nw-648: an offset PAST the cap is an empty page, not a clamp. Clamping
    // made `offset=2000` silently return rows 1000..2000 a second time; a
    // caller paging a large vault now sees the end, and the total header
    // tells it how much it could not reach.
    let limit = if offset > LIST_NOTES_LIMIT_MAX {
        0
    } else {
        limit
    };
    // nw-648 review: a malformed request is refused before any vault lookup
    // or count — it is a 400 whatever the vault, not a 404 because the vault
    // also happens to be unknown.
    if params.after.is_some() && params.offset.is_some() {
        return Err(ApiError::bad_request(
            "`after` and `offset` cannot be combined; page with one or the other",
        ));
    }
    let vault = params.vault.as_deref().filter(|uid| !uid.is_empty());
    if let Some(after) = params.after.as_deref() {
        validate_notes_cursor(after, vault)?;
    }
    let tag = params.tag.as_deref().filter(|uid| !uid.is_empty());
    let (total, notes, next_after) = if let Some(tag_uid) = tag {
        // nw-988: a direct read by tag (see `list_notes_for_tag_after`), never
        // a context expansion, so the cost follows the tag's notes only.
        if params.offset.is_some() {
            return Err(ApiError::bad_request(
                "a tag listing pages with `after`, not `offset`",
            ));
        }
        let found = match state.store.lookup_tag(tag_uid) {
            Ok(found) => found,
            Err(nestweaver_store::StoreError::NotFound) => {
                return Err(ApiError::not_found(format!("tag '{tag_uid}' not found")));
            }
            Err(error) => return Err(error.into()),
        };
        if vault.is_some_and(|uid| uid != found.vault_uid) {
            return Err(ApiError::not_found(format!(
                "tag '{tag_uid}' is not in vault '{}'",
                vault.unwrap_or_default()
            )));
        }
        // nw-1139: the count is first-page-only; a cursor page skips it and
        // the header, and the client keeps the first page's total.
        let total = if params.after.is_none() {
            Some(state.store.count_notes_for_tag(tag_uid)?)
        } else {
            None
        };
        let page = state
            .store
            .list_notes_for_tag_after(tag_uid, params.after.as_deref(), limit)?;
        (total, page.notes, page.next_after)
    } else {
        let total = match vault {
            Some(uid) => {
                // An unknown vault is a 404, not an empty page that reads as
                // "this vault has no notes". Any OTHER store failure propagates:
                // a broken database is not a missing vault.
                match state.store.lookup_vault(uid) {
                    Ok(_) => {}
                    Err(nestweaver_store::StoreError::NotFound) => {
                        return Err(ApiError::not_found(format!("vault '{uid}' not found")));
                    }
                    Err(error) => return Err(error.into()),
                }
                state.store.count_notes_in_vault(uid)?
            }
            None => state.store.count_notes()?,
        };
        // Without `offset` this is a cursor listing (the first page is simply
        // `after` = none), which is what lets it hand out the next cursor.
        let (notes, next_after) = if params.offset.is_some() {
            (state.store.list_notes_page(vault, limit, offset)?, None)
        } else {
            let page = state
                .store
                .list_notes_after(vault, params.after.as_deref(), limit)?;
            (page.notes, page.next_after)
        };
        (Some(total), notes, next_after)
    };
    let json = serde_json::to_value(&notes)?;
    let mut response = Json(json).into_response();
    let headers = response.headers_mut();
    if let Some(total) = total {
        headers.insert(
            LIST_NOTES_TOTAL_HEADER,
            axum::http::HeaderValue::from(total),
        );
    }
    if let Some(next) = next_after {
        let encoded: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
        // Form-urlencoded output is visible ASCII, so this cannot fail; if it
        // somehow did, a missing cursor would read as "end", so fail loudly.
        let value = axum::http::HeaderValue::from_str(&encoded).map_err(|error| {
            ApiError::internal(format!("next-page cursor is not a header value: {error}"))
        })?;
        headers.insert(LIST_NOTES_NEXT_AFTER_HEADER, value);
    }
    Ok(response)
}

#[derive(Deserialize)]
pub struct WikilinkRequest {
    pub source_uid: String,
    pub target: String,
}

pub async fn resolve_wikilink(
    State(state): State<Arc<AppState>>,
    Json(request): Json<WikilinkRequest>,
) -> Result<Response, ApiError> {
    let destination = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let source = state
            .store
            .lookup_note(&request.source_uid)
            .map_err(|error| match error {
                nestweaver_store::StoreError::NotFound => {
                    ApiError::not_found("Wikilink source note not found")
                }
                other => ApiError::from(other),
            })?;
        let vault = state.store.lookup_vault(&source.vault_uid)?;
        let notes = state.store.list_notes(Some(&source.vault_uid))?;
        let headings = state.store.list_headings_by_vault(&source.vault_uid)?;
        nestweaver_engine::index_md::resolve_note_wikilink(
            &source,
            &notes,
            &headings,
            &request.target,
            std::path::Path::new(&vault.root_path),
        )
        .map_err(|code| {
            let message = match code {
                "wikilink_ambiguous" => {
                    "Wikilink has multiple possible destinations in this vault."
                }
                "wikilink_heading_missing" => {
                    "Wikilink heading was not found in its destination note."
                }
                _ => "Wikilink destination was not found in this vault.",
            };
            ApiError::conflict_with_body(message, json!({"error": code, "message": message}))
        })
    })
    .await
    .map_err(|error| ApiError::internal(format!("Wikilink resolution failed: {error}")))??;
    Ok(Json(destination).into_response())
}

#[cfg(all(test, unix))]
#[path = "note_files_test.rs"]
mod note_files_test;

fn read_local_note_body(
    store: &nestweaver_store::GraphStore,
    note: &nestweaver_schema::Note,
) -> Result<Option<String>, ApiError> {
    let relative = IndexedFilePath::new(&note.file_path)
        .ok_or_else(|| ApiError::bad_request("invalid note file path"))?;
    let Ok(vault) = store.lookup_vault(&note.vault_uid) else {
        return Ok(None);
    };
    let Ok(mut file) = relative.open_regular(std::path::Path::new(&vault.root_path)) else {
        return Ok(None);
    };
    let mut body = String::new();
    Ok(file.read_to_string(&mut body).ok().map(|_| body))
}

pub async fn note_by_uid(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
) -> Result<Response, ApiError> {
    let note = match state.store.lookup_note(&uid) {
        Ok(note) => note,
        Err(_) => {
            if let Some(fed) = state.federation.get() {
                match fed
                    .lookup("note_get", &json!({"uid":uid,"include_body":true}))
                    .await
                {
                    crate::federation::LookupOutcome::Found {
                        source,
                        value: remote,
                    } => {
                        return Ok(Json(json!({"note":{"uid":uid,"title":remote["title"],"file_path":remote["path"],"note_kind":remote["note_kind"],"word_count":remote["word_count"],"vault_uid":"","pagerank_score":0.0},"headings":[],"sections":[],"body":remote["body"],"_federation":{"source":source,"freshness":"unknown","read_only":true,"unsupported":["remote-note-navigation","remote-edits"]}})).into_response());
                    }
                    crate::federation::LookupOutcome::Missing => {}
                    outcome => return Err(outcome.into_error()),
                }
            }
            return Err(ApiError::not_found(format!("note '{uid}' not found")));
        }
    };

    let headings = state.store.headings_in_note(&uid)?;
    let sections = state.store.sections_in_note(&uid)?;

    let body = read_local_note_body(&state.store, &note)?.unwrap_or_default();

    Ok(Json(json!({
        "note": note,
        "headings": headings,
        "sections": sections,
        "body": body,
    }))
    .into_response())
}

#[derive(Deserialize)]
pub struct BacklinksParams {
    pub limit: Option<usize>,
}

/// GET `/api/v1/brain/backlinks/{uid}` — same default/cap as notes-list.
pub async fn backlinks(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
    Query(params): Query<BacklinksParams>,
) -> Result<Response, ApiError> {
    let limit = params
        .limit
        .unwrap_or(LIST_NOTES_DEFAULT_LIMIT)
        .min(LIST_NOTES_LIMIT_MAX);
    state.admit_vault_derivation()?;
    let links = state.store.wikilink_sources_to_note(&uid)?;
    let total = links.len();
    let truncated = total > limit;
    let backlinks: Vec<_> = links.into_iter().take(limit).collect();
    Ok(Json(json!({
        "backlinks": backlinks,
        "count": backlinks.len(),
        "total": total,
        "truncated": truncated,
        "limit": limit,
    }))
    .into_response())
}

#[derive(serde::Serialize)]
struct UnlinkedMention {
    note_uid: String,
    title: String,
    path: String,
    snippet: String,
}

pub async fn unlinked_mentions(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
) -> Result<Response, ApiError> {
    let note = state
        .store
        .lookup_note(&uid)
        .map_err(|_| ApiError::not_found(format!("note '{uid}' not found")))?;

    let title = &note.title;
    if title.is_empty() {
        return Ok(Json(serde_json::Value::Array(vec![])).into_response());
    }

    // Get all notes that wikilink to this note so we can exclude them
    let backlinks = state.store.wikilink_sources_to_note(&uid)?;
    let linked_uids: std::collections::HashSet<&str> = backlinks
        .iter()
        .map(|b| b.source_note_uid.as_str())
        .collect();

    // List all notes in the same vault
    let all_notes = state.store.list_notes(Some(&note.vault_uid))?;
    let title_lower = title.to_lowercase();

    let mut mentions = Vec::new();

    for candidate in &all_notes {
        // Skip the note itself and notes that already wikilink to it
        if candidate.uid == uid || linked_uids.contains(candidate.uid.as_str()) {
            continue;
        }

        // An unavailable candidate cannot contribute a snippet.
        let Ok(Some(content)) = read_local_note_body(&state.store, candidate) else {
            continue;
        };

        if let Some(snippet) = mention_snippet(&content, &title_lower) {
            mentions.push(UnlinkedMention {
                note_uid: candidate.uid.clone(),
                title: candidate.title.clone(),
                path: candidate.file_path.clone(),
                snippet: snippet.to_string(),
            });
        }
    }

    let json = serde_json::to_value(&mentions)?;
    Ok(Json(json).into_response())
}

#[derive(Clone, Deserialize)]
pub struct BrainSearchParams {
    pub q: Option<String>,
    pub limit: Option<usize>,
    pub workspace: Option<String>,
    pub scope: Option<String>,
}

pub async fn brain_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<BrainSearchParams>,
) -> Result<Response, ApiError> {
    let state2 = state.clone();
    let query = params.clone();
    let (response, local_truncated) =
        crate::rank_events::with_rank_event(&state, move || brain_search_response(&state2, params))
            .await?;
    let Some(fed) = state.federation.get().filter(|f| f.is_configured()) else {
        return Ok(response);
    };
    // A local workspace ID is not proof of remote membership. Only the all
    // workspace can safely include upstream rows.
    let selected = workspaces::workspace_param(query.workspace.as_deref(), query.scope.as_deref());
    if selected.is_some_and(|id| id != "all") {
        return Ok(response);
    }
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let local: serde_json::Value = serde_json::from_slice(&bytes)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 500);
    let result = fed
        .search_with_local_truncation(
            "brain_search",
            &json!({"query":query.q.unwrap_or_default(),"limit":limit}),
            local,
            limit,
            local_truncated,
        )
        .await;
    Ok(Json(result).into_response())
}

fn brain_search_response(
    state: &Arc<AppState>,
    params: BrainSearchParams,
) -> Result<(Response, bool), ApiError> {
    let q = params.q.unwrap_or_default();
    if q.is_empty() {
        return Err(ApiError::bad_request("query parameter 'q' is required"));
    }
    let limit = params.limit.unwrap_or(20).clamp(1, 500);
    let workspace_param =
        workspaces::workspace_param(params.workspace.as_deref(), params.scope.as_deref());
    if let Some(workspace_param) = workspace_param {
        let workspace = workspaces::resolve_workspace(&state.store, Some(workspace_param))?;
        let search = scoped_brain_search(state, &workspace, &q, limit)?;
        let meta = workspaces::p1_meta_for_result_set(
            &workspace,
            search.result_state,
            search.unsupported,
            search.provenance,
            Some(limit),
            search.results.len(),
            search.total_count,
        );
        let local_truncated = search.total_count.is_some_and(|n| n > search.results.len());
        return Ok((
            Json(json!({"results": search.results, "_meta": meta})).into_response(),
            local_truncated,
        ));
    }

    // Use tantivy if available, otherwise fall back to lookup_notes_by_title
    if let Some(tantivy) = &state.tantivy {
        match tantivy.search(&q, limit) {
            Ok(hits) => {
                let hits = retain_graph_backed_search_hits(&state.store, hits);
                let json = serde_json::to_value(&hits)?;
                return Ok((Json(json).into_response(), false));
            }
            Err(e) => {
                tracing::warn!(error = %e, "tantivy search failed, falling back to title lookup");
            }
        }
    }

    let notes = state.store.lookup_notes_by_title(&q)?;
    let local_truncated = notes.len() > limit;
    let hits: Vec<_> = notes
        .into_iter()
        .take(limit)
        .map(workspaces::note_search_hit)
        .collect();
    // Standalone search keeps its bare array. Federation needs the clipping
    // bit separately, since its final cap cannot see the rows omitted here.
    Ok((Json(hits).into_response(), local_truncated))
}

struct ScopedBrainSearch {
    results: Vec<serde_json::Value>,
    provenance: Vec<P1Provenance>,
    result_state: &'static str,
    unsupported: Vec<&'static str>,
    total_count: Option<usize>,
}

struct TantivyScopedNotes {
    results: Vec<serde_json::Value>,
    /// Matching in-scope document count; absent when graph validation drops
    /// stale documents and the current graph population is unknown.
    total_count: Option<usize>,
    /// True when matching documents exceed the returned prefix or graph
    /// validation found stale search documents.
    truncated: bool,
    saturated: bool,
}

/// Full-text note search via Tantivy, filtered to workspace membership.
///
/// Returns `Ok(None)` when the Tantivy query fails so callers can fall back
/// to the substring path (which must disclose `note-body-search` as
/// unsupported).
fn tantivy_scoped_note_search(
    state: &Arc<AppState>,
    tantivy: &TantivyIndex,
    workspace: &workspaces::ResolvedWorkspace,
    q: &str,
    limit: usize,
) -> Result<Option<TantivyScopedNotes>, ApiError> {
    let project_note_uids: Option<HashSet<String>> = if workspace.kind == WorkspaceKind::Project {
        Some(
            state
                .store
                .list_project_note_uids(workspace.uid.as_deref().unwrap_or_default())?
                .into_iter()
                .collect(),
        )
    } else {
        None
    };
    let vault_uid = (workspace.kind == WorkspaceKind::Vault)
        .then_some(workspace.uid.as_deref().unwrap_or_default());
    let selected_notes = project_note_uids
        .as_ref()
        .map(|uids| uids.iter().cloned().collect::<Vec<_>>());
    let (hits, total) = match tantivy.search_note_scope(
        q,
        limit,
        vault_uid,
        selected_notes.as_deref(),
    ) {
        Ok(page) => page,
        Err(error) => {
            tracing::warn!(error = %error, "scoped tantivy search failed, falling back to scoped title lookup");
            return Ok(None);
        }
    };
    let returned_before_graph_check = hits.len();
    let hits = retain_graph_backed_search_hits(&state.store, hits);
    let results: Vec<_> = hits
        .into_iter()
        .filter(|hit| hit_in_workspace(state, workspace, project_note_uids.as_ref(), &hit.hit))
        .map(|hit| serde_json::to_value(hit).unwrap_or(serde_json::Value::Null))
        .collect();
    // A stale search document is not a graph-backed result. Do not present its
    // document count as an exact current graph population.
    let graph_mismatch = results.len() != returned_before_graph_check;
    Ok(Some(TantivyScopedNotes {
        truncated: total > results.len() || graph_mismatch,
        total_count: (!graph_mismatch).then_some(total),
        saturated: graph_mismatch || (results.is_empty() && total > 0),
        results,
    }))
}

fn hit_in_workspace(
    state: &Arc<AppState>,
    workspace: &workspaces::ResolvedWorkspace,
    project_note_uids: Option<&HashSet<String>>,
    hit: &SearchHit,
) -> bool {
    match workspace.kind {
        WorkspaceKind::Vault => workspace.uid.as_deref() == Some(hit.vault_uid.as_str()),
        WorkspaceKind::Project => {
            let Some(note_uids) = project_note_uids else {
                return false;
            };
            // Join the hit back to its owning note: note docs carry the
            // note uid directly; heading/section docs resolve through the
            // store. Tag docs are vault-level, never project members.
            let note_uid = match hit.kind.as_str() {
                "note" => Some(hit.uid.clone()),
                "heading" => state
                    .store
                    .lookup_heading(&hit.uid)
                    .ok()
                    .map(|heading| heading.note_uid),
                "section" => state
                    .store
                    .lookup_section(&hit.uid)
                    .ok()
                    .map(|section| section.note_uid),
                _ => None,
            };
            note_uid.is_some_and(|uid| note_uids.contains(&uid))
        }
        WorkspaceKind::All | WorkspaceKind::Repo => true,
    }
}

fn scoped_brain_search(
    state: &Arc<AppState>,
    workspace: &workspaces::ResolvedWorkspace,
    q: &str,
    limit: usize,
) -> Result<ScopedBrainSearch, ApiError> {
    if workspace.kind == WorkspaceKind::Repo {
        let page = workspaces::symbols_for_query(&state.store, q, workspace, limit)?;
        let total_count = page.total_count;
        let result_state = page.result_state("partial");
        let results = page
            .items
            .into_iter()
            .map(workspaces::symbol_search_hit)
            .collect();
        return Ok(ScopedBrainSearch {
            results,
            provenance: vec![P1Provenance::local_graph_store("repo-scoped symbol search")],
            result_state,
            unsupported: vec!["note-search"],
            total_count: Some(total_count),
        });
    }

    if workspace.kind == WorkspaceKind::Project {
        let symbol_page = workspaces::symbols_for_query(&state.store, q, workspace, limit)?;
        let remaining = limit.saturating_sub(symbol_page.items.len());

        if let Some(tantivy) = &state.tantivy
            && let Some(scoped) =
                tantivy_scoped_note_search(state, tantivy, workspace, q, remaining)?
        {
            let symbols_truncated = symbol_page.is_truncated();
            let total_count = scoped
                .total_count
                .map(|note_total| symbol_page.total_count + note_total);
            let mut results: Vec<_> = symbol_page
                .items
                .into_iter()
                .map(workspaces::symbol_search_hit)
                .collect();
            results.extend(scoped.results);
            let result_state = if results.is_empty() {
                if scoped.saturated {
                    "partial"
                } else {
                    "no-match"
                }
            } else if symbols_truncated || scoped.truncated {
                "truncated"
            } else {
                "partial"
            };
            return Ok(ScopedBrainSearch {
                results,
                provenance: vec![
                    P1Provenance::local_graph_store("project-scoped symbol search"),
                    P1Provenance::local_tantivy("project-scoped note search"),
                ],
                result_state,
                unsupported: vec!["project-components"],
                total_count,
            });
        }

        // Substring fallback: note titles/paths only, so note bodies are
        // disclosed as unsearched.
        let note_page = workspaces::notes_for_query(&state.store, q, workspace, remaining)?;
        let total_count = symbol_page.total_count + note_page.total_count;
        let mut results: Vec<_> = symbol_page
            .items
            .into_iter()
            .map(workspaces::symbol_search_hit)
            .collect();
        results.extend(note_page.items.into_iter().map(workspaces::note_search_hit));
        let result_state = if total_count == 0 {
            "no-match"
        } else if limit > 0 && total_count > results.len() {
            "truncated"
        } else {
            "partial"
        };
        return Ok(ScopedBrainSearch {
            results,
            provenance: vec![P1Provenance::local_graph_store(
                "project-scoped brain search",
            )],
            result_state,
            unsupported: vec!["project-components", "note-body-search"],
            total_count: Some(total_count),
        });
    }

    if workspace.kind == WorkspaceKind::All
        && let Some(tantivy) = &state.tantivy
    {
        match tantivy.search(q, limit) {
            Ok(hits) => {
                let hits = retain_graph_backed_search_hits(&state.store, hits);
                let saturated = limit > 0 && hits.len() >= limit;
                let results: Vec<_> = hits
                    .into_iter()
                    .map(|hit| serde_json::to_value(hit).unwrap_or(serde_json::Value::Null))
                    .collect();
                let result_state = if results.is_empty() {
                    if saturated { "partial" } else { "no-match" }
                } else if saturated {
                    "truncated"
                } else {
                    "complete"
                };
                let total_count = if saturated { None } else { Some(results.len()) };
                return Ok(ScopedBrainSearch {
                    results,
                    provenance: vec![P1Provenance::local_tantivy("brain search")],
                    result_state,
                    unsupported: Vec::new(),
                    total_count,
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "tantivy search failed, falling back to scoped title lookup");
            }
        }
    }

    if workspace.kind == WorkspaceKind::Vault
        && let Some(tantivy) = &state.tantivy
        && let Some(scoped) = tantivy_scoped_note_search(state, tantivy, workspace, q, limit)?
    {
        let result_state = if scoped.results.is_empty() {
            if scoped.saturated {
                "partial"
            } else {
                "no-match"
            }
        } else if scoped.truncated {
            "truncated"
        } else {
            "complete"
        };
        return Ok(ScopedBrainSearch {
            results: scoped.results,
            provenance: vec![P1Provenance::local_tantivy("vault-scoped brain search")],
            result_state,
            unsupported: Vec::new(),
            total_count: scoped.total_count,
        });
    }

    // Substring fallback (Tantivy absent or failed): matches note
    // titles/paths only, never bodies, so coverage is never reported as
    // complete and the gap is disclosed.
    let page = workspaces::notes_for_query(&state.store, q, workspace, limit)?;
    let total_count = page.total_count;
    let result_state = page.result_state("partial");
    let results = page
        .items
        .into_iter()
        .map(workspaces::note_search_hit)
        .collect();
    Ok(ScopedBrainSearch {
        results,
        provenance: vec![P1Provenance::local_graph_store(match workspace.kind {
            WorkspaceKind::Vault => "vault-scoped note search",
            _ => "scoped note search fallback",
        })],
        result_state,
        unsupported: vec!["note-body-search"],
        total_count: Some(total_count),
    })
}

/// Drop Tantivy hits whose note identity is absent from the graph so search
/// cannot present a ghost UID as a real note (404 on `/brain/note/{uid}`).
#[derive(Serialize)]
struct GraphBackedSearchHit {
    #[serde(flatten)]
    hit: SearchHit,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_path: Option<String>,
}

fn retain_graph_backed_search_hits(
    store: &nestweaver_store::GraphStore,
    hits: Vec<SearchHit>,
) -> Vec<GraphBackedSearchHit> {
    hits.into_iter()
        .filter_map(|hit| {
            let note_uid = if hit.kind.eq_ignore_ascii_case("note") || hit.uid.starts_with("note:")
            {
                Some(hit.uid.as_str())
            } else if !hit.note_uid.is_empty() {
                Some(hit.note_uid.as_str())
            } else {
                None
            };
            let file_path = match note_uid {
                Some(uid) => {
                    let note = store.lookup_note(uid).ok()?;
                    (note.vault_uid == hit.vault_uid).then_some(note.file_path)
                }
                None => None,
            };
            Some(GraphBackedSearchHit { hit, file_path })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nestweaver_schema::{Note, NoteKind, Vault};
    use nestweaver_store::GraphStore;

    #[tokio::test]
    async fn title_fallback_returns_bounded_search_rows_with_or_without_tantivy() {
        use nestweaver_schema::{Project, Repo};

        for with_index in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let store = GraphStore::in_memory().unwrap();
            let index = with_index
                .then(|| TantivyIndex::open_or_create(&temp.path().join("search")).unwrap());
            for (name, title, score) in [
                ("selected", "title:*", Some(1.25)),
                ("other", "TITLE:*", None),
                ("partial", "title:* is not an exact title", None),
                ("recovery", "Recovery", None),
            ] {
                let vault_uid = format!("vlt:{name}");
                store
                    .insert_vault(&Vault {
                        uid: vault_uid.clone(),
                        name: name.into(),
                        root_path: temp.path().join(name).display().to_string(),
                        instance_id: "review".into(),
                    })
                    .unwrap();
                let note = Note {
                    uid: format!("note:{name}"),
                    vault_uid,
                    file_path: format!("{name}.md"),
                    title: title.into(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: "fixture".into(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: score,
                    embedding: None,
                };
                store.insert_note(&note).unwrap();
                if let Some(index) = &index {
                    index
                        .update_note(
                            &note.uid,
                            &note.title,
                            &note.vault_uid,
                            &["recoverywitness".into()],
                            &[],
                            &[],
                            &[],
                        )
                        .unwrap();
                }
            }
            store
                .insert_project(&Project {
                    uid: "project:selected".into(),
                    name: "Selected".into(),
                    summary: None,
                    instance_id: "review".into(),
                })
                .unwrap();
            store
                .batch_insert_project_note_edges(&[("project:selected", "note:selected")])
                .unwrap();
            store
                .insert_repo(&Repo {
                    uid: "repo:selected".into(),
                    url: "https://example.invalid/selected.git".into(),
                    indexed_sha: "fixture".into(),
                    staleness_commits_behind: 0,
                    instance_id: "review".into(),
                    name: None,
                    root_path: None,
                })
                .unwrap();
            if let Some(index) = &index {
                assert!(
                    index.search("title:*", 20).is_err(),
                    "fixture must force fallback"
                );
            }
            let state = AppState::new(store, index, temp.path().join("graph.lbug"));
            let search = |q: &str, limit, workspace: Option<&str>| {
                let (response, _) = brain_search_response(
                    &state,
                    BrainSearchParams {
                        q: Some(q.into()),
                        limit: Some(limit),
                        workspace: workspace.map(str::to_owned),
                        scope: None,
                    },
                )
                .unwrap_or_else(|error| panic!("{}", error.message));
                async move {
                    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
                }
            };

            let expected = json!({
                "uid": "note:selected", "kind": "Note", "title": "title:*",
                "file_path": "selected.md", "vault_uid": "vlt:selected", "score": 1.25,
            });
            let rows = search("title:*", 20, None).await;
            let rows = rows
                .as_array()
                .expect("unscoped search remains a JSON array");
            assert_eq!(rows.len(), 2, "case-insensitive exact matches only");
            assert!(rows.contains(&expected), "{rows:?}");
            let other = rows.iter().find(|row| row["uid"] == "note:other").unwrap();
            assert_eq!(other["score"], 0.0);
            let bounded = search("title:*", 1, None).await;
            assert_eq!(bounded, json!([rows[0]]), "keep the existing prefix order");
            assert_eq!(search("noexactwitness", 20, None).await, json!([]));

            for workspace in ["vlt:selected", "project:selected"] {
                let scoped = search("title:*", 20, Some(workspace)).await;
                assert_eq!(scoped["results"], json!([expected]), "{scoped}");
                assert!(
                    scoped["_meta"]["trust"]["unsupported"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("note-body-search"))
                );
            }
            let repo = search("title:*", 20, Some("repo:selected")).await;
            assert_eq!(repo["results"], json!([]));
            if with_index {
                let full_text = search("recoverywitness", 20, None).await;
                assert!(full_text.as_array().unwrap().iter().any(|hit| {
                    hit["uid"] == "note:recovery" && hit["score"].as_f64().unwrap_or(0.0) > 0.0
                }));
            }
        }
    }

    #[test]
    fn review_vault_search_filters_before_global_top_hits() {
        let temp = tempfile::tempdir().unwrap();
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_vault(&Vault {
                uid: "vlt:selected".into(),
                name: "Selected".into(),
                root_path: temp.path().display().to_string(),
                instance_id: "review".into(),
            })
            .unwrap();
        let note = Note {
            uid: "note:selected:target".into(),
            vault_uid: "vlt:selected".into(),
            file_path: "target.md".into(),
            title: "Target".into(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: "h".into(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        };
        store.insert_note(&note).unwrap();
        let index = TantivyIndex::open_or_create(&temp.path().join("search")).unwrap();
        for n in 0..8 {
            index
                .update_note(
                    &format!("note:foreign:{n}"),
                    "needle",
                    "vlt:foreign",
                    &["needle".into()],
                    &[],
                    &[],
                    &[],
                )
                .unwrap();
        }
        index
            .update_note(
                &note.uid,
                &note.title,
                &note.vault_uid,
                &["needle".into()],
                &[],
                &[],
                &[],
            )
            .unwrap();
        assert!(
            !index
                .search("needle", 4)
                .unwrap()
                .iter()
                .any(|hit| hit.uid == note.uid),
            "precondition: global top hits exclude the selected vault"
        );
        let state = AppState::new(store, None, temp.path().join("graph.lbug"));
        let workspace = workspaces::ResolvedWorkspace {
            id: "vault:selected".into(),
            kind: WorkspaceKind::Vault,
            uid: Some("vlt:selected".into()),
            label: "Selected".into(),
        };
        let result = tantivy_scoped_note_search(&state, &index, &workspace, "needle", 1)
            .unwrap_or_else(|error| panic!("{}", error.message))
            .unwrap();
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0]["uid"], note.uid);
        assert_eq!(result.total_count, Some(1));
        assert!(!result.truncated);
    }

    fn hit(uid: &str, kind: &str) -> SearchHit {
        SearchHit {
            uid: uid.to_string(),
            kind: kind.to_string(),
            title: uid.to_string(),
            vault_uid: "vlt:notes".to_string(),
            note_uid: String::new(),
            score: 1.0,
        }
    }

    #[test]
    fn graph_missing_note_hits_are_dropped_from_search() {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_vault(&Vault {
                uid: "vlt:notes".to_string(),
                name: "Notes".to_string(),
                root_path: "/tmp/notes".to_string(),
                instance_id: "local".to_string(),
            })
            .unwrap();
        store
            .insert_note(&Note {
                uid: "note:notes:real".to_string(),
                vault_uid: "vlt:notes".to_string(),
                file_path: "real.md".to_string(),
                title: "Real".to_string(),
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

        let kept = retain_graph_backed_search_hits(
            &store,
            vec![
                hit("note:notes:ghost", "note"),
                hit("note:notes:real", "note"),
                hit("sym:test:greet", "symbol"),
            ],
        );
        let uids: Vec<&str> = kept.iter().map(|h| h.hit.uid.as_str()).collect();
        assert_eq!(uids, vec!["note:notes:real", "sym:test:greet"]);
        let response = serde_json::to_value(&kept).unwrap();
        assert_eq!(response[0]["file_path"], "real.md");
        assert!(response[1].get("file_path").is_none());
        assert!(
            !uids.contains(&"note:notes:ghost"),
            "a UID that 404s on brain/note must not appear as a search hit"
        );
    }
}
