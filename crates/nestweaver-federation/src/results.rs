//! Result-shaping helpers shared by every hybrid routing path: counting and
//! extracting result items, merging local + server responses (RRF + scope-hash
//! dedup, structured-schema preservation, fan-out concatenation), and
//! injecting `_meta` provenance / staleness annotations.

use std::collections::{HashMap, HashSet};

use nestweaver_schema::uid::normalize_search_symbol_canonical_id;
use serde_json::Value;

use crate::dedup::{
    EntityKey, VaultMappings, entity_key_for_uid, has_unique_canonical_identities,
    identify_tiers_with_vault_mappings, reconcile_vault_pairs_with_mappings,
};
use crate::merge::rrf_merge_with_vault_mappings;

#[derive(Clone, Copy)]
struct SearchCountMetadata {
    lower_bound: Option<u64>,
    complete: bool,
}

fn search_count_metadata(value: &Value, result_count: usize) -> SearchCountMetadata {
    let total = value.get("total_matches").and_then(Value::as_u64);
    let returned = value.get("returned_matches").and_then(Value::as_u64);
    let relation = value.get("total_matches_relation").and_then(Value::as_str);
    let truncated = value.get("truncated").and_then(Value::as_bool);
    let actual = result_count as u64;

    let valid = match (total, returned, relation, truncated) {
        (Some(total), Some(returned), Some("eq"), Some(truncated)) => {
            returned == actual && total >= returned && truncated == (returned < total)
        }
        (Some(total), Some(returned), Some("gte"), Some(true)) => {
            returned == actual && total >= returned
        }
        _ => false,
    };
    let complete = valid
        && matches!(
            (total, returned, relation, truncated),
            (Some(total), Some(returned), Some("eq"), Some(false))
                if returned == total
        );

    SearchCountMetadata {
        lower_bound: total.filter(|_| valid),
        complete,
    }
}

/// Return the stable logical identity carried by a `brain_search` row.
///
/// The shared schema parser enforces the exact constructor grammar before
/// removing the instance component. This layer additionally checks that the
/// row's presentation kind agrees with the parsed UID domain. Symbols must also
/// carry a validated edit-stable canonical ID; their line-sensitive UID is
/// never used as a federation proof identity. Older or malformed responses
/// remain visible but unkeyed and cannot prove union cardinality.
fn brain_search_logical_uid(value: &Value) -> Option<String> {
    brain_search_entity(value).map(|entity| entity.key)
}

/// The [`EntityKey`] of a `brain_search` row (schema-parsed uid, presentation
/// kind agreeing with the uid family). nw-901: a tag row carries kind `"tag"`,
/// not `"note"`, so it was previously never keyed. nw-902: the vault hash is
/// reconciled across tiers by `dedup::reconcile_vault_pairs`.
fn brain_search_entity(value: &Value) -> Option<EntityKey> {
    let uid = value.get("uid").and_then(Value::as_str)?;
    let kind = value.get("kind").and_then(Value::as_str)?;
    let title = value.get("title").and_then(Value::as_str);
    let entity = entity_key_for_uid(uid, None, title)?;
    match entity.family {
        // nw-999: presentation casing is not identity; a capitalised `Note`
        // row is its `note` twin.
        "note" | "tag" => kind.eq_ignore_ascii_case(entity.family).then_some(entity),
        "sym" => {
            kind.strip_prefix("Symbol/")
                .filter(|symbol_kind| !symbol_kind.is_empty())?;
            let canonical_id = value.get("canonical_id").and_then(Value::as_str)?;
            let key = normalize_search_symbol_canonical_id(uid, canonical_id)?;
            Some(entity.with_key(key))
        }
        _ => None,
    }
}

fn has_proven_unique_search_identities(items: &[Value]) -> bool {
    let mut seen = HashSet::with_capacity(items.len());
    items
        .iter()
        .all(|item| brain_search_logical_uid(item).is_some_and(|uid| seen.insert(uid)))
}

struct RankedSearchResult {
    value: Value,
    score: f64,
    tiebreaker: String,
}

/// Brain-search-only weighted RRF keyed by canonical entity UID.
///
/// The generic merger intentionally keeps its symbol scope-hash identity for
/// every non-search tool. Search rows need a different contract because notes
/// may have no location and concise symbols omit presentation metadata.
fn merge_brain_search_items(
    local_items: Vec<Value>,
    server_items: Vec<Value>,
    mappings: &VaultMappings,
) -> (Vec<Value>, u64, bool) {
    const RRF_K: f64 = 60.0;
    const LOCAL_WEIGHT: f64 = 1.5;
    const SERVER_WEIGHT: f64 = 1.0;

    let mut local_entities: Vec<Option<EntityKey>> =
        local_items.iter().map(brain_search_entity).collect();
    let mut server_entities: Vec<Option<EntityKey>> =
        server_items.iter().map(brain_search_entity).collect();
    let vault_unproven = {
        let mut local_keys: Vec<&mut EntityKey> = local_entities.iter_mut().flatten().collect();
        let mut server_keys: Vec<&mut EntityKey> = server_entities.iter_mut().flatten().collect();
        reconcile_vault_pairs_with_mappings(&mut local_keys, &mut server_keys, mappings)
    };

    let mut keyed: HashMap<String, RankedSearchResult> = HashMap::new();
    let mut unkeyed = Vec::new();

    for (source, items, entities, weight) in [
        ("local", local_items, local_entities, LOCAL_WEIGHT),
        ("server", server_items, server_entities, SERVER_WEIGHT),
    ] {
        for (rank, (value, entity)) in items.into_iter().zip(entities).enumerate() {
            let score = weight / (rank as f64 + RRF_K + 1.0);
            if let Some(uid) = entity.map(|e| e.key) {
                if let Some(existing) = keyed.get_mut(&uid) {
                    existing.score += score;
                } else {
                    keyed.insert(
                        uid.clone(),
                        RankedSearchResult {
                            value,
                            score,
                            tiebreaker: uid,
                        },
                    );
                }
            } else {
                unkeyed.push(RankedSearchResult {
                    tiebreaker: format!("\u{7f}{source}:{rank}:{value}"),
                    value,
                    score,
                });
            }
        }
    }

    let proven_identity_count = keyed.len() as u64;
    let mut ranked: Vec<RankedSearchResult> = keyed.into_values().chain(unkeyed).collect();
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.tiebreaker.cmp(&b.tiebreaker))
    });
    (
        ranked.into_iter().map(|result| result.value).collect(),
        proven_identity_count,
        vault_unproven,
    )
}

/// The one rule for a merged total over overlapping tiers, shared by the
/// `brain_search` envelope and the structured `brain_context` /
/// `code_context` / `project_context` envelope. Tier totals are NEVER summed
/// (the tiers overlap): the total is the exact union count only when both
/// tiers are `complete` (exact, untruncated, uniquely identified rows), and
/// otherwise a conservative lower bound -- the largest tier lower bound, the
/// proven union size, or 1 when anything was returned.
fn combine_totals(
    complete: bool,
    union_count: u64,
    local_lower_bound: Option<u64>,
    server_lower_bound: Option<u64>,
    returned: u64,
) -> (u64, &'static str) {
    if complete {
        (union_count, "eq")
    } else {
        (
            local_lower_bound
                .unwrap_or(0)
                .max(server_lower_bound.unwrap_or(0))
                .max(union_count)
                .max(u64::from(returned > 0)),
            "gte",
        )
    }
}

fn union_expansion_terms(local: &Value, server: &Value) -> Vec<String> {
    let mut terms = Vec::new();
    for value in [local, server] {
        if let Some(items) = value.get("expansion_terms").and_then(Value::as_array) {
            for term in items.iter().filter_map(Value::as_str) {
                if !terms.iter().any(|existing| existing == term) {
                    terms.push(term.to_string());
                }
            }
        }
    }
    terms
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Merge the `semantic_applied` / `degraded_components` honesty fields across
/// the two tiers of a federated response.
///
/// These fields exist so a caller can tell "no semantic leg ran" apart from
/// "the field is not implemented on this path". Rebuilding a merged response
/// without them re-creates exactly that ambiguity, so they are merged here
/// rather than dropped.
///
/// Used by BOTH federated merges: the flat `{ results: [...] }` envelope
/// ([`merge_json_results`], serving `brain_search`) and the structured
/// `connected` envelope ([`merge_structured_results`], serving `brain_context`
/// and `project_context`). Both rebuild their response field by field, so both
/// have to re-add these deliberately. The rules below are identical for the two
/// callers; only their *reachability* differs, noted inline where it matters.
///
/// Merge rules, and why:
///
/// - `semantic_applied` is **conjunctive (AND across contributing tiers)**. The
///   merged result set is a union of rows from every tier, so the property can
///   only be claimed for the whole answer if it holds for every tier that
///   contributed to it. If one tier ran a semantic leg and the other did not,
///   part of the merged ranking is purely lexical, and reporting `true` would
///   overclaim on those rows. `false` is the honest, conservative answer. For
///   `brain_search` the merge is trivial — it is keyword/BM25-only everywhere,
///   so both tiers report `false` — but for `brain_context` /
///   `project_context` a real semantic leg exists and either tier can report
///   `true` on its own.
///
///   **Known limitation, deliberately accepted:** this collapses two states a
///   caller might want to tell apart. "Neither tier ran a semantic leg" and
///   "local ran one, the server did not" both emit `semantic_applied: false`.
///   For `brain_search` that mixed state is hypothetical; on the structured
///   path it is **reachable today** — two independently configured daemons can
///   differ in whether an embedding model is loaded, so a merged
///   `brain_context` can genuinely mix a semantically-ranked tier with a
///   lexical one and will report `false`. The AND is still the correct answer
///   (a union containing purely lexical rows cannot claim the property for the
///   whole answer), it is simply less informative than the two-tier truth.
///
///   It is NOT encoded here. A single boolean cannot carry per-tier
///   provenance, and inventing a vocabulary to encode it would put values into
///   `degraded_components` that no consumer understands — the field's
///   documented vocabulary is exactly `"semantic"` (README,
///   docs/server-mode.md, `agent_guide`) and agents are told it means retrieval
///   fell back to lexical ranking. Note the mixed case is also NOT a
///   degradation: a tier that never requested a semantic leg did not fall back
///   from one, so nothing may be added to `degraded_components` on its account.
///   If callers ever need to distinguish it, it belongs in `_meta` as explicit
///   per-tier provenance, not smuggled into this list.
///
/// - `degraded_components` is a **deduplicated union**, in local-then-server
///   encounter order. Degradation is a property of the merged answer as a
///   whole: if a component was degraded while producing any tier's rows, the
///   rows the caller received are affected by that degradation, so it must be
///   visible. Intersection or local-only would hide a real, server-side
///   degradation behind a healthy local tier. Order is insertion order (not
///   sorted) so the output is deterministic and matches the surrounding
///   `union_expansion_terms` convention.
///
///   **Blind spot, also accepted:** the union is over *tiers*, not over rows
///   that survived the merge. A tier that contributed zero surviving rows still
///   flags the merged answer degraded — reachable via `query_merge` when the
///   server returns nothing, and via `query_fallback`, where the server is
///   queried precisely because local was sparse. Over-reporting degradation is
///   the safe direction (the alternative silently drops a real degradation), so
///   this is intentional, not an oversight.
///
///   `semantic_applied` has the **identical** blind spot, in the same
///   direction: it too is computed over tiers, not over surviving rows. A
///   server that returns `connected: []` with `semantic_applied: false`, merged
///   with a local tier that ranked semantically, yields a merged row set that
///   is entirely local and entirely semantically ranked — reported as `false`.
///   Under-claiming is the safe direction for a property (as over-reporting is
///   for a degradation), so both are accepted rather than fixed by weighting
///   the fields by surviving-row provenance.
///
/// - **A tier that omits `semantic_applied` forces the merged value to
///   `false`** — we cannot claim a property we were not told about.
///   Reachability differs per tool, and the difference is load-bearing:
///
///   - `brain_search` and `brain_context`: **not reachable.** Both go through
///     `dispatch::dispatch_typed_brain_search` / `dispatch_typed_brain_context`,
///     which insert both keys unconditionally, and both proto responses carry
///     them as *typed* fields (`BrainSearchResponse`, `BrainContextResponse`),
///     so proto3 scalar defaults decode an older server to `false`/`[]` rather
///     than to an absent field. Here the branch is defensive only, and not a
///     supported way to detect an old server.
///
///   - `project_context`: **reachable.** `ProjectContextResponse` is
///     `{ string result_json = 1; }` — no typed honesty fields at all — and
///     `dispatch_typed_project_context` returns the parsed `result_json`
///     untouched, inserting nothing. Both fields therefore ride *inside* the
///     JSON, and `tool_project_context` has an early-return envelope for a
///     project with no members that emits `connected: []` and **neither**
///     field. A federated `project_context` where one side's project is empty
///     still enters the structured branch, so the AND below really can see a
///     silent tier and force `false` even when every surviving row came from a
///     tier that genuinely applied semantic ranking. That under-claims, which
///     is the safe direction, but it is a real case and not a hypothetical.
///     If BOTH tiers are empty projects, `any_reported` is false and neither
///     field is emitted — worth knowing, because `agent_guide` tells agents
///     `brain_context` / `project_context` always emit `degraded_components`.
///
/// - **If no tier reports either field, nothing is emitted.** Inventing
///   `semantic_applied: false` out of two silent tiers would destroy the very
///   signal these fields carry: an entirely absent field still has to read as
///   "not implemented on this path" at the top level. This also keeps the
///   merge a no-op for tools (regex_search, count_patterns, …) that never had
///   these fields.
fn merge_honesty_fields(local: &Value, server: &Value, response: &mut Value) {
    let tiers = [local, server];
    let any_reported = tiers.iter().any(|value| {
        value.get("semantic_applied").is_some() || value.get("degraded_components").is_some()
    });
    if !any_reported {
        return;
    }

    let mut semantic_applied = true;
    let mut degraded: Vec<String> = Vec::new();
    for value in tiers {
        semantic_applied &= value
            .get("semantic_applied")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(items) = value.get("degraded_components").and_then(Value::as_array) {
            for component in items.iter().filter_map(Value::as_str) {
                push_unique(&mut degraded, component.to_string());
            }
        }
    }

    response["semantic_applied"] = Value::Bool(semantic_applied);
    response["degraded_components"] = serde_json::json!(degraded);
    // The typed daemon transport carries the structured explanation beside
    // `degraded_components`. Preserve it through the JSON merge as well;
    // otherwise a daemon-routed MCP response would lose the actionable cause
    // as soon as it was combined with a local tier. Local-first matches the
    // surrounding provenance/encounter-order convention.
    if let Some(detail) = tiers
        .iter()
        .find_map(|value| value.get("semantic_unavailable").filter(|v| !v.is_null()))
    {
        response["semantic_unavailable"] = detail.clone();
    }
}

/// Count the number of result items in a JSON response.
///
/// Handles both `{ "results": [...] }` envelope and bare arrays.
pub fn count_results(value: &Value) -> usize {
    if let Some(arr) = value.as_array() {
        arr.len()
    } else if let Some(results) = value.get("results").and_then(|v| v.as_array()) {
        results.len()
    } else if let Some(items) = value.get("items").and_then(|v| v.as_array()) {
        items.len()
    } else if let Some(connected) = value.get("connected").and_then(|v| v.as_array()) {
        // Structured responses (brain_context / project_context) carry their
        // payload in `connected` — count those so the fallback threshold is
        // meaningful instead of always treating the whole object as 1 result.
        connected.len()
    } else if value.is_object() {
        // A single object counts as 1 result.
        1
    } else {
        0
    }
}

/// Set (or replace) the `_meta.stale_repos` provenance on a response, creating
/// the `_meta` object if absent. No-op for non-object responses.
///
/// nw-315: the body moved to `nestweaver_schema::provenance`, which is the one
/// place the key spelling is written down. This stays as the federation-facing
/// name so callers do not have to know that.
pub fn set_stale_repos(result: &mut Value, stale: &[String]) {
    nestweaver_schema::provenance::set_stale_repos(result, stale);
}

/// Extract the result items array from a JSON response.
pub fn extract_result_items(value: &Value) -> Vec<Value> {
    if let Some(arr) = value.as_array() {
        arr.clone()
    } else if let Some(results) = value.get("results").and_then(|v| v.as_array()) {
        results.clone()
    } else if let Some(items) = value.get("items").and_then(|v| v.as_array()) {
        items.clone()
    } else if value.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
        vec![value.clone()]
    } else {
        vec![]
    }
}

/// Merge two JSON responses by concatenating their result arrays and
/// deduplicating via scope-hash identity.
pub fn merge_json_results(local: &Value, server: &Value) -> Value {
    merge_json_results_with_vault_mappings(local, server, &VaultMappings::new())
}

/// Merge with operator-authorized vault identity bindings for this upstream.
pub fn merge_json_results_with_vault_mappings(
    local: &Value,
    server: &Value,
    mappings: &VaultMappings,
) -> Value {
    let local_items = extract_result_items(local);
    let server_items = extract_result_items(server);
    let is_brain_search =
        local.get("total_matches").is_some() || server.get("total_matches").is_some();
    let local_count = search_count_metadata(local, local_items.len());
    let server_count = search_count_metadata(server, server_items.len());
    let local_identities_complete = has_proven_unique_search_identities(&local_items);
    let server_identities_complete = has_proven_unique_search_identities(&server_items);

    let (values, proven_identity_count, vault_unproven) = if is_brain_search {
        merge_brain_search_items(local_items, server_items, mappings)
    } else {
        let merged = rrf_merge_with_vault_mappings(local_items, server_items, mappings);
        (
            merged.into_iter().map(|mr| mr.value).collect(),
            0_u64,
            false,
        )
    };
    let returned = values.len() as u64;

    let mut response = wrap_merged_response(values, &["local", "server"]);
    if is_brain_search {
        let complete = local_count.complete
            && server_count.complete
            && local_identities_complete
            && server_identities_complete
            && !vault_unproven;
        let (total, relation) = combine_totals(
            complete,
            if vault_unproven {
                0
            } else {
                proven_identity_count
            },
            local_count.lower_bound,
            server_count.lower_bound,
            returned,
        );
        response["query"] = local
            .get("query")
            .or_else(|| server.get("query"))
            .cloned()
            .unwrap_or(Value::String(String::new()));
        response["engine"] = Value::String("hybrid".to_string());
        response["total_matches"] = Value::from(total);
        response["total_matches_relation"] = Value::String(relation.to_string());
        response["returned_matches"] = Value::from(returned);
        response["truncated"] = Value::Bool(relation != "eq" || returned < total);
        let expansion_terms = union_expansion_terms(local, server);
        response["expansion_terms"] = serde_json::json!(expansion_terms);
    }

    // `wrap_merged_response` emits only `results` + `_meta`, so every field the
    // tiers reported has to be re-added deliberately. The honesty fields are
    // merged (not copied) — see `merge_honesty_fields` for the rules — and are
    // a no-op for tools that never carried them.
    merge_honesty_fields(local, server, &mut response);
    let warnings: Vec<_> = [("local", local), ("server", server)]
        .into_iter()
        .filter_map(|(tier, v)| {
            v.get("engine_warning")
                .filter(|w| !w.is_null())
                .map(|w| serde_json::json!({"tier":tier,"warning":w}))
        })
        .collect();
    if !warnings.is_empty() {
        response["engine_warnings"] = serde_json::json!(warnings);
    }

    // nw-557 F2: `wrap_merged_response` rebuilds the envelope, which dropped
    // a lookup miss's `status`/`error`. When BOTH tiers missed (a clean local
    // miss sent to the upstream as "sparse"), the merged answer is still a
    // miss and must say so; when either tier found something it is not.
    let is_miss = |value: &Value| value.get("status").and_then(Value::as_str) == Some("not_found");
    if is_miss(local) && is_miss(server) {
        for key in ["status", "error", "message", "did_you_mean", "targets"] {
            if let Some(value) = local.get(key).or_else(|| server.get(key)) {
                response[key] = value.clone();
            }
        }
    }

    response
}

/// Tool-specific lookup disposition, shared by routing and composition.
/// Missing requires an explicit miss or a valid, genuinely empty summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupDisposition {
    Found,
    Missing,
    Ambiguous,
    Incomplete,
    Invalid,
}

pub fn lookup_disposition(tool: &str, value: &Value) -> LookupDisposition {
    use LookupDisposition as D;
    if value
        .get("status")
        .is_some_and(|status| !status.is_string())
    {
        return D::Invalid;
    }
    match value.get("status").and_then(Value::as_str) {
        Some("not_found") => return D::Missing,
        Some("ambiguous") => return D::Ambiguous,
        Some("found" | "ok") | None => {}
        Some(_) => return D::Invalid,
    }
    if !value.is_object() || value.get("error").is_some() {
        return D::Invalid;
    }
    match tool {
        "note_get" => {
            if value
                .get("uid")
                .and_then(Value::as_str)
                .is_some_and(|uid| !uid.is_empty())
            {
                D::Found
            } else {
                D::Invalid
            }
        }
        "get_summary" => {
            let Some(rows) = value.get("summaries").and_then(Value::as_array) else {
                return D::Invalid;
            };
            let total = value.get("total").and_then(Value::as_u64);
            let returned = value.get("returned").and_then(Value::as_u64);
            if value.get("total").is_some() && total.is_none()
                || value.get("returned").is_some() && returned != Some(rows.len() as u64)
                || total.is_some_and(|total| total < rows.len() as u64)
            {
                return D::Invalid;
            }
            if !rows.is_empty() || total.is_some_and(|total| total > 0) {
                D::Found
            } else if total == Some(0) && returned == Some(0) {
                D::Missing
            } else {
                D::Invalid
            }
        }
        "read_symbols" => {
            if value
                .get("symbols")
                .and_then(Value::as_array)
                .is_some_and(|rows| !rows.is_empty())
                && value
                    .get("not_found")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            {
                D::Found
            } else {
                D::Incomplete
            }
        }
        _ => D::Invalid,
    }
}

/// Compose named lookup contracts before considering generic result envelopes.
/// Merge keeps the local singular answer/ambiguity; a clean local miss can
/// be answered by the upstream. Primary routing selects its answer separately.
pub fn compose_tool_results(
    tool: &str,
    local: &Value,
    server: &Value,
    mappings: &VaultMappings,
) -> Value {
    if matches!(tool, "note_get" | "get_summary") {
        let local_miss = lookup_disposition(tool, local) == LookupDisposition::Missing;
        let server_miss = lookup_disposition(tool, server) == LookupDisposition::Missing;
        return if local_miss && !server_miss {
            server.clone()
        } else {
            local.clone()
        };
    }
    if tool != "read_symbols" {
        let mut result = merge_structured_results_with_vault_mappings(local, server, mappings);
        // Both successful context tiers rebuild their envelope. Keep preflight
        // observations separate from RRF/vault identity and ranked-node caps.
        if tool == "brain_context"
            && local.get("connected").is_some_and(Value::is_array)
            && server.get("connected").is_some_and(Value::is_array)
        {
            nestweaver_schema::responses::ContextAmbiguityDisclosure::merge(local, server)
                .stamp_into(&mut result);
        }
        return result;
    }
    let rows = |value: &Value| {
        value
            .get("symbols")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let symbols: Vec<Value> = rrf_merge_with_vault_mappings(rows(local), rows(server), mappings)
        .into_iter()
        .map(|row| row.value)
        .collect();
    let mut out = local.clone();
    // Keep per-target ambiguity, truncation, budget and suggestion explanations.
    for key in ["ambiguous", "dropped", "qualifier_ignored", "did_you_mean"] {
        let mut combined = Vec::new();
        for tier in [local, server] {
            if let Some(values) = tier.get(key).and_then(Value::as_array) {
                for value in values {
                    if !combined.contains(value) {
                        combined.push(value.clone());
                    }
                }
            }
        }
        out[key] = Value::Array(combined);
    }
    // Both tiers executed the identical target request. Their explicit
    // not_found dispositions are authoritative, including suffix/container
    // resolution and resolved symbols omitted by a token budget. Returned
    // windows cannot reconstruct the resolver's grammar or dropped targets.
    fn dispositions(value: &Value) -> Option<&Vec<Value>> {
        value
            .get("not_found")
            .and_then(Value::as_array)
            .filter(|entries| entries.iter().all(Value::is_string))
    }
    let local_missing = dispositions(local);
    let server_missing = dispositions(server);
    let mut missing = Vec::new();
    match (local_missing, server_missing) {
        (Some(local), Some(server)) => {
            for target in local {
                if server.contains(target) && !missing.contains(target) {
                    missing.push(target.clone());
                }
            }
        }
        _ => {
            // A synthesized typed miss may lack target dispositions. Keep
            // explicit misses from the other tier; do not infer resolution
            // from absent/malformed fields or from neighboring windows.
            for entries in [local_missing, server_missing].into_iter().flatten() {
                for target in entries {
                    if !missing.contains(target) {
                        missing.push(target.clone());
                    }
                }
            }
        }
    }
    out["symbols"] = Value::Array(symbols);
    out["not_found"] = Value::Array(missing);
    out["truncated"] = Value::Bool([local, server].iter().any(|tier| tier["truncated"] == true));
    if local
        .get("budget_exceeded_by_first_symbol")
        .is_none_or(Value::is_null)
        && let Some(budget) = server.get("budget_exceeded_by_first_symbol")
    {
        out["budget_exceeded_by_first_symbol"] = budget.clone();
    }
    let mut suggestions = serde_json::Map::new();
    for tier in [server, local] {
        if let Some(entries) = tier
            .get("did_you_mean_by_target")
            .and_then(Value::as_object)
        {
            for (target, value) in entries {
                if out["not_found"]
                    .as_array()
                    .is_some_and(|missing| missing.iter().any(|v| v == target))
                {
                    suggestions.insert(target.clone(), value.clone());
                }
            }
        }
    }
    if out["not_found"].as_array().is_some_and(Vec::is_empty) {
        out["did_you_mean"] = Value::Array(Vec::new());
    }
    out["did_you_mean_by_target"] = Value::Object(suggestions);
    if (!out["symbols"].as_array().is_none_or(Vec::is_empty)
        || !out["ambiguous"].as_array().is_none_or(Vec::is_empty)
        || !out["dropped"].as_array().is_none_or(Vec::is_empty))
        && let Some(object) = out.as_object_mut()
        && object.get("status").and_then(Value::as_str) == Some("not_found")
    {
        for key in ["status", "error", "message"] {
            object.remove(key);
        }
    }
    out
}

/// Fan-out composition retaining regex planner work and both tier explanations.
/// Counts are summed work/scope visits, never cross-tier unique scope counts.
pub fn compose_fanout_results(tool: &str, local: &Value, server: &Value) -> Value {
    let mut out = concat_fanout(local, server);
    if tool != "regex_search" {
        return out;
    }
    for flag in ["scanned_fallback", "stale_index", "truncated"] {
        out[flag] = Value::Bool(local[flag] == true || server[flag] == true);
    }
    let counts = [
        "ready_scopes",
        "dirty_scopes",
        "error_scopes",
        "posting_hits",
        "hydrated_candidates",
        "scanned_candidates",
    ];
    let mut tiers = serde_json::Map::new();
    for (tier_name, value) in [("local", local), ("server", server)] {
        let mut stats = serde_json::Map::new();
        for key in counts.into_iter().chain([
            "timings",
            "note",
            "truncation_reason",
            "truncated",
            "scanned_fallback",
            "stale_index",
        ]) {
            if let Some(value) = value.get(key) {
                stats.insert(key.to_owned(), value.clone());
            }
        }
        tiers.insert(tier_name.to_owned(), Value::Object(stats));
    }
    for key in counts {
        out[key] = Value::from(
            local[key]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(server[key].as_u64().unwrap_or(0)),
        );
    }
    for key in ["planning_ms", "hydration_ms", "verification_ms", "total_ms"] {
        out["timings"][key] = Value::from(
            local["timings"][key]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(server["timings"][key].as_u64().unwrap_or(0)),
        );
    }
    let mut reasons =
        vec!["Federated planner counts are tier-scope visits; timings sum tier work.".to_string()];
    for (name, value) in [("local", local), ("server", server)] {
        if let Some(text) = value["note"].as_str().filter(|text| !text.is_empty()) {
            reasons.push(format!("{name}: {text}"));
        }
        if let Some(reason) = value["truncation_reason"].as_str() {
            reasons.push(format!("{name} truncation: {reason}"));
        }
    }
    out["note"] = Value::String(reasons.join("; "));
    if out["truncation_reason"].is_null() {
        out["truncation_reason"] = server["truncation_reason"].clone();
    }
    out["planner_work"] = serde_json::json!({"scope_counts":"tier-scope-visits", "timings":"summed-tier-work", "tiers":tiers});
    out
}

/// Merge two FanOut tool responses (regex_search, count_patterns) by CONCATENATING their row
/// arrays instead of symbol-deduping. Any top-level array field present in `server` is appended
/// to the same field in `local`; scalar fields and provenance/meta (`_`-prefixed) keep the local
/// value. This preserves every aggregate row — the whole point of FanOut vs Merge.
pub fn concat_fanout(local: &Value, server: &Value) -> Value {
    // Boolean "not everything was returned" flags must be OR-ed across tiers — if
    // EITHER side truncated, the combined result is truncated. Keeping the local
    // value would report `truncated:false` while hiding a server-side cap.
    const COMPLETENESS_FLAGS: &[&str] = &["truncated", "capped", "limit_hit", "partial"];
    let mut out = local.clone();
    if let (Some(lo), Some(so)) = (out.as_object_mut(), server.as_object()) {
        for (k, sv) in so {
            if k.starts_with('_') {
                continue;
            }
            match (lo.get_mut(k), sv) {
                (Some(Value::Array(la)), Value::Array(sa)) => la.extend(sa.iter().cloned()),
                (Some(lv @ Value::Bool(_)), Value::Bool(true))
                    if COMPLETENESS_FLAGS.contains(&k.as_str()) =>
                {
                    *lv = Value::Bool(true);
                }
                (None, _) => {
                    lo.insert(k.clone(), sv.clone());
                }
                _ => {}
            }
        }
    }
    out
}

/// Merge two JSON responses, preserving structured schemas (e.g. brain_context's
/// `{ seeds, connected, unresolved_seeds, expansion_terms }`) when detected.
/// Falls back to flat `{ results: [...] }` envelope for non-structured responses.
/// Union of both tiers' `cross_repo_links`, deduplicated on (package, link_type).
///
/// Where both tiers report the same link, the higher `confidence` wins: they are
/// two independent estimates of one fact, not two facts.
fn merge_cross_repo_links(local: &Value, server: &Value) -> Vec<Value> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut best: HashMap<(String, String), Value> = HashMap::new();

    for tier in [local, server] {
        let Some(links) = tier.get("cross_repo_links").and_then(|v| v.as_array()) else {
            continue;
        };
        for link in links {
            let key = (
                link.get("package")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                link.get("link_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            );
            let confidence = link
                .get("confidence")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            match best.get(&key) {
                Some(existing) => {
                    let existing_confidence = existing
                        .get("confidence")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0);
                    if confidence > existing_confidence {
                        best.insert(key, link.clone());
                    }
                }
                None => {
                    order.push(key.clone());
                    best.insert(key, link.clone());
                }
            }
        }
    }

    order
        .into_iter()
        .filter_map(|key| best.remove(&key))
        .collect()
}

pub fn merge_structured_results(local: &Value, server: &Value) -> Value {
    merge_structured_results_with_vault_mappings(local, server, &VaultMappings::new())
}

/// Merge with operator-authorized vault identity bindings for this upstream.
pub fn merge_structured_results_with_vault_mappings(
    local: &Value,
    server: &Value,
    mappings: &VaultMappings,
) -> Value {
    let local_connected = local.get("connected").and_then(|v| v.as_array());
    let server_connected = server.get("connected").and_then(|v| v.as_array());

    if let (Some(lc), Some(sc)) = (local_connected, server_connected) {
        let merged_connected = rrf_merge_with_vault_mappings(lc.clone(), sc.clone(), mappings);
        let merged_values: Vec<Value> = merged_connected
            .into_iter()
            .map(|mr| {
                let mut v = mr.value;
                if let Value::Object(ref mut map) = v {
                    map.insert(
                        "_provenance".to_string(),
                        serde_json::to_value(mr.provenance).unwrap_or(Value::Null),
                    );
                    map.insert(
                        "_confidence".to_string(),
                        serde_json::to_value(mr.confidence).unwrap_or(Value::Null),
                    );
                    map.insert("_rrf_score".to_string(), Value::from(mr.score));
                }
                v
            })
            .collect();

        let mut seeds = local
            .get("seeds")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // nw-903: one entity resolved as a seed on BOTH tiers is one seed. A
        // server seed is dropped only when its canonical key is among the LOCAL
        // seeds (never against other server seeds, so distinct server-side
        // overloads that share a key all survive); rows without a canonical
        // key are always kept. `shared_seeds` counts each matched local key
        // once and corrects the summed `seeds_expanded` below.
        let mut shared_seeds = 0_u64;
        if let Some(server_seeds) = server.get("seeds").and_then(|v| v.as_array()) {
            let (seed_ids, server_seed_ids, _) =
                identify_tiers_with_vault_mappings(&seeds, server_seeds, mappings);
            let local_keys: HashSet<String> = seed_ids
                .into_iter()
                .flatten()
                .filter_map(|id| id.entity)
                .filter(|e| e.canonical)
                .map(|e| e.key)
                .collect();
            let mut matched: HashSet<String> = HashSet::new();
            for (seed, id) in server_seeds.iter().zip(server_seed_ids) {
                let key = id
                    .and_then(|id| id.entity)
                    .filter(|e| e.canonical)
                    .map(|e| e.key);
                match key {
                    Some(key) if local_keys.contains(&key) => {
                        if matched.insert(key) {
                            shared_seeds += 1;
                        }
                    }
                    _ => seeds.push(seed.clone()),
                }
            }
        }

        let mut unresolved = local
            .get("unresolved_seeds")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if let Some(su) = server.get("unresolved_seeds").and_then(|v| v.as_array()) {
            unresolved.extend(su.iter().cloned());
        }

        let mut expansion = local
            .get("expansion_terms")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if let Some(se) = server.get("expansion_terms").and_then(|v| v.as_array()) {
            expansion.extend(se.iter().cloned());
        }

        let mut result = serde_json::json!({
            "seeds": seeds,
            "connected": merged_values,
        });
        if !unresolved.is_empty() {
            result["unresolved_seeds"] = Value::Array(unresolved);
        }
        if !expansion.is_empty() {
            result["expansion_terms"] = Value::Array(expansion);
        }
        // Additive accounting: the merged `connected` array draws from BOTH tiers,
        // so these counts are the SUM, not the local-only value — otherwise an
        // agent that reads tokens_used/token_budget to decide whether to fetch more
        // context reasons against a number that doesn't match the payload it got.
        // The one correction is `seeds_expanded`: a seed both tiers expanded is
        // one seed. It is applied only when BOTH tiers explicitly report
        // `seeds_truncated: false` (a cut tier may not have expanded a listed
        // seed, so subtracting could undercount); otherwise the plain sum stays.
        for key in ["seeds_expanded", "tokens_used", "token_budget"] {
            let l = local.get(key).and_then(|v| v.as_u64());
            let s = server.get(key).and_then(|v| v.as_u64());
            match (l, s) {
                (Some(a), Some(b)) => {
                    let sum = a.saturating_add(b);
                    let both_uncut = [local, server].iter().all(|tier| {
                        tier.get("seeds_truncated").and_then(Value::as_bool) == Some(false)
                    });
                    result[key] = Value::from(if key == "seeds_expanded" && both_uncut {
                        sum.saturating_sub(shared_seeds)
                    } else {
                        sum
                    });
                }
                (Some(a), None) => result[key] = Value::from(a),
                (None, Some(b)) => result[key] = Value::from(b),
                (None, None) => {}
            }
        }
        // Header/identity scalars: keep the local value (they describe the caller's
        // project, not a per-tier count).
        for key in ["project", "project_uid", "external_refs"] {
            if let Some(val) = local.get(key) {
                result[key] = val.clone();
            }
        }

        // `cross_repo_links` is a UNION, not a local-only copy: an upstream tier
        // sees links a local graph cannot. Dropping it entirely — which this
        // rebuilt envelope did — is worse than either, because
        // `ContextResult::cross_repo_links` is a REQUIRED field, so the CLI's
        // `serde_json::from_value` failed outright the moment both tiers
        // answered. `nestweaver context` was broken for anyone with an upstream
        // configured, and only for them.
        //
        // Deduplicated on (package, link_type) keeping the HIGHER confidence:
        // the same dependency seen by both tiers is one link, and the stronger
        // of two independent estimates is the better one to report.
        let merged_links = merge_cross_repo_links(local, server);
        if !merged_links.is_empty() {
            result["cross_repo_links"] = Value::Array(merged_links);
        } else if local.get("cross_repo_links").is_some()
            || server.get("cross_repo_links").is_some()
        {
            // Present-but-empty is not the same as absent to a required field.
            result["cross_repo_links"] = Value::Array(Vec::new());
        }

        // RECOMPUTED from the merged payload, never summed. `rrf_merge`
        // deduplicates, so `local + server` overcounts by exactly the overlap —
        // and these two describe the arrays the caller is holding, unlike the
        // additive accounting above which describes work done by each tier.
        if local.get("seeds_resolved").is_some() || server.get("seeds_resolved").is_some() {
            let seeds_len = result["seeds"].as_array().map_or(0, Vec::len);
            result["seeds_resolved"] = Value::from(seeds_len);
        }
        // nw-393. The SEED cap, merged across tiers.
        //
        // `seed_resolution_limit` is a compile-time BOUND, not a count — both
        // tiers run the same `SEED_NAME_MATCH_LIMIT` — so it is CARRIED, never
        // summed. Summing a bound would state a limit neither tier applied.
        //
        // `seeds_truncated` is the OR: a seed cut on EITHER tier means the
        // merged seed set is short, and a `false` from the other tier cannot
        // undo that.
        //
        // `seed_matches_total` is SUMMED — but the sum cannot be exact, and
        // saying so is the whole point of carrying a relation. The
        // matched-but-CUT symbols never reach the payload, so unlike
        // `seeds_resolved` above (which is recomputed from the merged array
        // precisely because `rrf_merge` deduplicates) there is nothing here to
        // deduplicate against: a repo indexed on BOTH tiers is counted twice
        // and we cannot detect it. So whenever both tiers contributed a total,
        // the merged relation is forced to `gte` — the sum is an honest LOWER
        // BOUND, which is exactly what `SearchTotal`'s `gte` already means.
        // Reporting a two-tier sum as `eq` would be the one answer that is
        // affirmatively wrong.
        let local_total = local.get("seed_matches_total").and_then(Value::as_u64);
        let server_total = server.get("seed_matches_total").and_then(Value::as_u64);
        if local_total.is_some() || server_total.is_some() {
            let summed = local_total
                .unwrap_or(0)
                .saturating_add(server_total.unwrap_or(0));
            result["seed_matches_total"] = Value::from(summed);
            let either_is_gte = [
                local.get("seed_matches_total_relation"),
                server.get("seed_matches_total_relation"),
            ]
            .iter()
            .flatten()
            .any(|v| v.as_str() == Some("gte"));
            let both_contributed = local_total.is_some() && server_total.is_some();
            result["seed_matches_total_relation"] =
                Value::from(if either_is_gte || both_contributed {
                    "gte"
                } else {
                    "eq"
                });
        }
        // nw-113: each tier listed up to the owner cap, so the merge can hold
        // twice that. Re-apply it: owners rank after every real node and only
        // `MODULE_OWNER_CONTEXT_CAP` stay. The omitted count is the owners
        // this cut dropped plus what the tiers counted; the tiers can share
        // repos, so their counts are combined by the larger, not the sum.
        let dropped_owners = result["connected"]
            .as_array_mut()
            .map_or(0, recap_module_owners);
        // The deduplicated union size (owner cap applied, row cap NOT yet) --
        // what the exact-total rule below counts.
        let union_len = result["connected"].as_array().map_or(0, Vec::len) as u64;
        let local_owners = local.get("module_owners_omitted").and_then(Value::as_u64);
        let server_owners = server.get("module_owners_omitted").and_then(Value::as_u64);
        if local_owners.is_some() || server_owners.is_some() || dropped_owners > 0 {
            let tiers = local_owners.unwrap_or(0).max(server_owners.unwrap_or(0));
            result["module_owners_omitted"] = Value::from(tiers + dropped_owners as u64);
        }
        let local_cut = local.get("seeds_truncated").and_then(Value::as_bool);
        let server_cut = server.get("seeds_truncated").and_then(Value::as_bool);
        if local_cut.is_some() || server_cut.is_some() {
            result["seeds_truncated"] =
                Value::from(local_cut.unwrap_or(false) || server_cut.unwrap_or(false));
        }
        if let Some(bound) = local
            .get("seed_resolution_limit")
            .or_else(|| server.get("seed_resolution_limit"))
            .and_then(Value::as_u64)
        {
            result["seed_resolution_limit"] = Value::from(bound);
        }

        // `limit` and `truncated` must survive AND be re-honoured.
        //
        // Carrying them through is not enough: each tier caps at the SAME
        // requested limit independently, so a merge of two capped tiers returns
        // up to 2x the cap. A caller asking for 1 could receive 2; an omitted
        // limit could return 1000 against a documented default of 500. Worse,
        // `truncated` from a single tier says nothing about whether the MERGED
        // list is short of the total.
        //
        // So the cap is reapplied to the merged array, and `truncated` is the
        // OR of "either tier truncated" and "the merge itself overflowed".
        let requested_limit = local
            .get("limit")
            .or_else(|| server.get("limit"))
            .and_then(Value::as_u64);
        let mut merged_overflowed = false;
        if let Some(limit) = requested_limit {
            let limit = limit as usize;
            if let Some(connected) = result["connected"].as_array_mut()
                && connected.len() > limit
            {
                connected.truncate(limit);
                merged_overflowed = true;
            }
            result["limit"] = Value::from(limit);
        }
        if local.get("truncated").is_some()
            || server.get("truncated").is_some()
            || merged_overflowed
        {
            let tier_truncated = |tier: &Value| {
                tier.get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let merged_truncated =
                merged_overflowed || tier_truncated(local) || tier_truncated(server);
            result["truncated"] = Value::from(merged_truncated);

            // nw-259(a). `truncated` alone sends a caller to the wrong knob, so
            // the CAUSE has to survive the merge with it — this envelope is
            // rebuilt key by key, and a key not re-added here is silently
            // dropped. Federating is precisely the case where a caller cannot
            // reason it out themselves.
            //
            // `token_budget` beats `limit` for the same reason it does on a
            // single tier: it is applied last, so raising the row cap alone
            // cannot get past it. `merged_overflowed` contributes `limit`,
            // because reapplying the requested cap to the merged array is a
            // ROW cut.
            fn tier_cause(tier: &Value) -> Option<&str> {
                tier.get("truncated_by").and_then(Value::as_str)
            }
            let cause = if [local, server]
                .iter()
                .any(|tier| tier_cause(tier) == Some("token_budget"))
            {
                Some("token_budget")
            } else if merged_overflowed
                || [local, server]
                    .iter()
                    .any(|tier| tier_cause(tier) == Some("limit"))
            {
                Some("limit")
            } else {
                None
            };
            match cause {
                Some(cause) if merged_truncated => {
                    result["truncated_by"] = Value::String(cause.to_string());
                }
                // Present-but-null, matching what the tools emit: a caller
                // parsing a fixed shape should not have to tell "absent
                // because complete" from "absent because dropped in a merge".
                _ if local.get("truncated_by").is_some()
                    || server.get("truncated_by").is_some() =>
                {
                    result["truncated_by"] = Value::Null;
                }
                _ => {}
            }
        }

        // Recomputed AFTER the cap above, so it describes the array the caller
        // is holding rather than the pre-truncation merge.
        if local.get("connected_count").is_some() || server.get("connected_count").is_some() {
            let connected_len = result["connected"].as_array().map_or(0, Vec::len);
            result["connected_count"] = Value::from(connected_len);
            result["returned"] = Value::from(connected_len);
        }
        // nw-320. This envelope is rebuilt key by key, so a field not re-added
        // here is silently dropped — which is exactly how a federated
        // `code_context` would have lost the pre-cap total the tool now
        // reports.
        //
        // nw-903: `total` follows the `brain_search` no-sum rule
        // ([`combine_totals`]). The tiers overlap (a repo indexed on both), so
        // summing double-counted every shared entity and tripped a false
        // `truncated_by: "limit"`. It is the exact union count only when both
        // tiers were complete (their `total` equals the rows they sent, not
        // truncated, every row uniquely identified by a canonical uid);
        // otherwise a lower bound. Owners the merge's owner cap dropped are
        // counted in `module_owners_omitted`, never in `total`, as on a single
        // tier.
        if local.get("total").is_some() || server.get("total").is_some() {
            let rows = |tier: &Value| {
                tier.get("connected")
                    .and_then(|c| c.as_array())
                    .cloned()
                    .unwrap_or_default()
            };
            let tier_total = |tier: &Value| {
                tier.get("total")
                    .and_then(Value::as_u64)
                    .unwrap_or(rows(tier).len() as u64)
            };
            let tier_complete = |tier: &Value| {
                let rows = rows(tier);
                tier_total(tier) == rows.len() as u64
                    && !tier
                        .get("truncated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    && has_unique_canonical_identities(&rows)
            };
            let connected_len = result["connected"].as_array().map_or(0, Vec::len) as u64;
            let vault_unproven =
                identify_tiers_with_vault_mappings(&rows(local), &rows(server), mappings).2;
            // No `_relation` marker is emitted on this envelope (it has no such
            // field): `truncated` is the only signal that `total` is a lower
            // bound rather than the exact union.
            let (total, _relation) = combine_totals(
                tier_complete(local) && tier_complete(server) && !vault_unproven,
                if vault_unproven { 0 } else { union_len },
                Some(tier_total(local)),
                Some(tier_total(server)),
                connected_len,
            );
            result["total"] = Value::from(if vault_unproven {
                total
            } else {
                total.max(connected_len)
            });
            if vault_unproven || total > connected_len {
                result["truncated"] = Value::from(true);
            }
        }
        // Reconciled LAST, because the `total` block above can flip
        // `truncated` on after the cause was resolved — which would leave a
        // caller holding `truncated: true` with `truncated_by: null`, the
        // exact silence this field exists to remove. A shortfall of the merged
        // array against the summed total is a ROW shortfall, so `limit` is the
        // cause; a budget cause already set above is never downgraded.
        if result["truncated"] == Value::Bool(true)
            && result
                .get("truncated_by")
                .is_none_or(|cause| cause.is_null())
            && (local.get("truncated_by").is_some() || server.get("truncated_by").is_some())
        {
            result["truncated_by"] = Value::String("limit".to_string());
        }
        // This envelope is rebuilt key by key above, so anything not re-added
        // here is silently dropped. `semantic_applied` / `degraded_components`
        // are merged (not copied) under the same rules as `merge_json_results`
        // — AND for the boolean, deduplicated union for the list, both omitted
        // when no tier reported either. See `merge_honesty_fields`.
        //
        // Why it matters MORE here than on the `brain_search` path: these two
        // tools have a real semantic leg, so the fields carry information
        // rather than being trivially `false`/`[]`, and the mixed case (one
        // tier ranked semantically, the other lexically — two daemons need not
        // agree on whether an embedding model is loaded) is reachable in
        // production. The AND rule collapses that mixed case into `false`,
        // which is correct-but-lossy: correct because the merged rows include
        // purely lexical ones, lossy because a caller cannot see which tier
        // ranked how. Per-tier provenance is deliberately NOT encoded in
        // `degraded_components` — that field's vocabulary is exactly
        // `"semantic"` and means "fell back from a requested semantic leg",
        // which is not what a mixed merge describes. If it is ever needed it
        // belongs in `_meta`.
        merge_honesty_fields(local, server, &mut result);
        inject_or_wrap_provenance(&mut result, &["local", "server"], &[]);
        result
    } else {
        merge_json_results_with_vault_mappings(local, server, mappings)
    }
}

/// Whether an upstream's `Ok` reply is a usable answer for `tool` (nw-1015,
/// nw-tw8v). A body that is not JSON arrives as a bare string, and a JSON
/// object can still lack the row array the tool returns; neither contributed
/// anything, so the result must not be stamped as if the server had.
///
/// A request-shape-independent form of [`reply_usable_for`].
pub fn reply_usable(tool: &str, reply: &Value) -> bool {
    reply_usable_for(tool, &Value::Null, reply)
}

/// [`reply_usable`] with the request `params`, which decide the reply shape of
/// `blast_radius` (`format: "sarif"` answers `runs`, not `affected_symbols`).
pub fn reply_usable_for(tool: &str, params: &Value, reply: &Value) -> bool {
    let array_at = |key: &str| reply.get(key).is_some_and(Value::is_array);
    match tool {
        "regex_search" | "brain_search" => array_at("results"),
        // The direct SearchSymbols RPC returns a bare array. A routed
        // server can wrap the same rows under results with provenance.
        "search_symbols" => reply.is_array() || array_at("results"),
        "brain_context" | "project_context" => array_at("connected"),
        // Every `brain_status_json` document carries a numeric `repo_count`.
        "brain_status" => reply.get("repo_count").is_some_and(Value::is_number),
        "brain_impact" => {
            array_at("impact_nodes")
                || reply.get("status").and_then(Value::as_str) == Some("not_found")
        }
        "blast_radius" => {
            if params.get("format").and_then(Value::as_str) == Some("sarif") {
                array_at("runs")
            } else {
                array_at("affected_symbols")
            }
        }
        // `AffectedTestsResult` always serialises its three tier arrays. A
        // resolver-stale refusal carries no tiers, only `refused: true` and a
        // `recommendation`; it is still the answer the caller needs.
        "affected_tests" => {
            array_at("tier_1") || reply.get("refused").and_then(Value::as_bool) == Some(true)
        }
        _ => reply.is_object() || reply.is_array(),
    }
}

/// Wrap merged results into a response envelope with provenance metadata.
pub fn wrap_merged_response(results: Vec<Value>, sources: &[&str]) -> Value {
    let mut response = serde_json::json!({ "results": results });
    nestweaver_schema::provenance::set(
        &mut response,
        nestweaver_schema::provenance::derived_scope(sources),
        sources,
        &[],
    );
    response
}

/// Inject `_meta` provenance into an existing JSON object response.
///
/// This is the inner helper; prefer [`inject_or_wrap_provenance`] which
/// also handles bare-array responses.
pub fn inject_provenance(result: &mut Value, sources: &[&str], stale_repos: &[String]) {
    nestweaver_schema::provenance::set(
        result,
        nestweaver_schema::provenance::derived_scope(sources),
        sources,
        stale_repos,
    );
}

/// Add provenance to a response, wrapping bare result arrays when needed.
///
/// Most structured RPC responses are JSON objects and can receive `_meta`
/// directly. A few legacy JSON RPCs, notably `search_symbols`, still return a
/// bare array. In the upstream-only fallback path callers still need to know
/// that the data came from the server, so preserve the array under `results`.
pub fn inject_or_wrap_provenance(result: &mut Value, sources: &[&str], stale_repos: &[String]) {
    nestweaver_schema::provenance::set_or_wrap(
        result,
        nestweaver_schema::provenance::derived_scope(sources),
        sources,
        stale_repos,
    );
}

/// nw-113: move `<module>` owners (recognised by UID) after every other
/// node of a merged `connected` array, keep
/// [`nestweaver_schema::MODULE_OWNER_CONTEXT_CAP`] of them, and return how
/// many were dropped.
fn recap_module_owners(connected: &mut Vec<Value>) -> usize {
    let is_owner = |node: &Value| {
        node.get("uid")
            .and_then(Value::as_str)
            .is_some_and(nestweaver_schema::uid::is_module_owner_uid)
    };
    let (real, owners): (Vec<Value>, Vec<Value>) = std::mem::take(connected)
        .into_iter()
        .partition(|node| !is_owner(node));
    let cap = nestweaver_schema::MODULE_OWNER_CONTEXT_CAP;
    let dropped = owners.len().saturating_sub(cap);
    *connected = real;
    connected.extend(owners.into_iter().take(cap));
    dropped
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// nw-371: THREE different JSON keys are spelled `stale_repos` and mean
    /// three different populations. This is not a defect — nothing decodes one
    /// as another today — but the NAMING is a trap, and the next author to
    /// "unify" them will be doing something that looks like cleanup.
    ///
    /// This test is that author's tripwire. If you are here because it failed,
    /// read this before changing it:
    ///
    /// 1. `_meta.stale_repos` (HERE, federation) — upstream servers whose data
    ///    is behind. Values are repo IDENTIFIERS as the upstream names them,
    ///    e.g. `github.com/acme/api`.
    /// 2. `stale_repos` on `hub_nodes` / `repo_map`
    ///    (`nestweaver-mcp/src/tools.rs`) — repos whose edges were built by an
    ///    older resolver. Values are repo UIDs, e.g. `repo:default:59d69492b3df`.
    /// 3. `stale_repos` on `stale_check` (same file) — repos BEHIND HEAD in git.
    ///    Values are git URLs, e.g. `file:///path/to/repo`.
    ///
    /// They are not interchangeable and must not be merged into one key: a
    /// caller that unions them gets a list whose values are three different
    /// kinds of string. nw-370 already faced this and deliberately added
    /// `resolver_stale_repos` as a FOURTH, differently-named field rather than
    /// overloading a third meaning onto this one — that precedent is the
    /// intended direction.
    #[test]
    fn context_composition_preserves_scoped_ambiguity_without_changing_ranked_rows() {
        let diagnostic = |uid: &str| {
            let mut value = nestweaver_schema::responses::name_lookup_ambiguous(
                "Same",
                None,
                json!([{"uid":uid,"name":"Same","file_path":"Same.md","start_line":0}]),
            );
            value["seed"] = json!("Same");
            value["candidate_total"] = json!(55);
            value["candidates_returned"] = json!(1);
            value["truncated"] = json!(true);
            value
        };
        let local = json!({"seeds":[],"connected":[{"uid":"note:local","title":"Unique","kind":"Note","location":"Unique.md"}]});
        let server = json!({"seeds":[],"connected":[{"uid":"note:server","title":"Remote","kind":"Note","location":"Remote.md"}]});
        let maps = VaultMappings::new();
        let control = compose_tool_results("brain_context", &local, &server, &maps);
        for (local_diag, server_diag) in [(true, false), (false, true), (true, true)] {
            let mut l = local.clone();
            let mut r = server.clone();
            if local_diag {
                l["ambiguous_seeds"] =
                    json!([diagnostic("note:local-same"), diagnostic("note:local-same")]);
            }
            if server_diag {
                r["ambiguous_seeds"] = json!([diagnostic("note:remote-same")]);
            }
            let merged = compose_tool_results("brain_context", &l, &r, &maps);
            assert_eq!(merged["connected"], control["connected"]);
            let entries = merged["ambiguous_seeds"].as_array().unwrap();
            assert_eq!(
                entries.len(),
                usize::from(local_diag) + usize::from(server_diag)
            );
            for entry in entries {
                let source = entry["_provenance"].as_str().unwrap();
                assert_eq!(entry["candidate_total"], 55);
                assert_eq!(entry["candidates_returned"], 1);
                assert_eq!(entry["truncated"], true);
                assert_eq!(
                    entry["candidate_uids"][0],
                    if source == "local" {
                        "note:local-same"
                    } else {
                        "note:remote-same"
                    }
                );
            }
        }
        assert!(control.get("ambiguous_seeds").is_none());
        let mut l = local.clone();
        l["output_budget"] = json!({"cuts":{"/ambiguous_seeds/0/candidates":{"items_omitted":5,"count_kind":"exact_completed_array"}}});
        let merged = compose_tool_results("brain_context", &l, &server, &maps);
        assert_eq!(
            merged["output_budget"]["cuts"]["/local/ambiguous_seeds/0/candidates"]["items_omitted"],
            5
        );
    }

    #[test]
    fn context_ambiguity_handles_remain_scoped_when_ranked_vaults_are_mapped() {
        let local_vault = nestweaver_schema::uid::vault_uid("local", "/vault");
        let server_vault = nestweaver_schema::uid::vault_uid("remote", "/vault");
        let tier = |vault: &str| {
            let uid = nestweaver_schema::uid::note_uid(vault, "Same.md");
            let mut d = nestweaver_schema::responses::name_lookup_ambiguous(
                "Same",
                None,
                json!([
                {"uid":uid,"name":"Same","file_path":"Same.md","start_line":0}]),
            );
            d["seed"] = json!("Same");
            d["candidate_total"] = json!(2);
            d["candidates_returned"] = json!(1);
            d["truncated"] = json!(true);
            json!({"seeds":[{"uid":uid,"kind":"note","title":"Same"}],"connected":[],"seeds_truncated":false,"seeds_expanded":1,"ambiguous_seeds":[d]})
        };
        let local = tier(&local_vault);
        let server = tier(&server_vault);
        let mappings = VaultMappings::from([(local_vault, server_vault)]);
        for maps in [VaultMappings::new(), mappings] {
            let expected = merge_structured_results_with_vault_mappings(&local, &server, &maps);
            let merged = compose_tool_results("brain_context", &local, &server, &maps);
            assert_eq!(merged["seeds"], expected["seeds"]);
            assert_eq!(merged["connected"], expected["connected"]);
            let d = merged["ambiguous_seeds"].as_array().unwrap();
            assert_eq!(d.len(), 2);
            assert_eq!(
                d[0]["candidate_uids"],
                local["ambiguous_seeds"][0]["candidate_uids"]
            );
            assert_eq!(
                d[1]["candidate_uids"],
                server["ambiguous_seeds"][0]["candidate_uids"]
            );
            assert_ne!(d[0]["candidate_uids"], d[1]["candidate_uids"]);
            assert_eq!(d[0]["_provenance"], "local");
            assert_eq!(d[1]["_provenance"], "server");
        }
    }

    #[test]
    fn lookup_composition_preserves_singular_statuses_and_partial_symbol_contract() {
        let maps = VaultMappings::new();
        let local = json!({"uid":"note:local","title":"Local"});
        let remote = json!({"uid":"note:remote","title":"Remote"});
        let ambiguous = json!({"status":"ambiguous","candidate_uids":["a","b"]});
        let miss = json!({"status":"not_found","message":"absent"});
        assert_eq!(
            compose_tool_results("note_get", &local, &remote, &maps),
            local
        );
        assert_eq!(
            compose_tool_results("note_get", &ambiguous, &remote, &maps),
            ambiguous
        );
        assert_eq!(
            compose_tool_results("note_get", &miss, &ambiguous, &maps),
            ambiguous
        );
        assert_eq!(compose_tool_results("note_get", &miss, &miss, &maps), miss);
        let summary = json!({"summaries":[{"text":"local"}],"matched_total":1});
        assert_eq!(
            compose_tool_results("get_summary", &summary, &remote, &maps),
            summary
        );
        let a = sym("local", "a", 1);
        let mut b = sym("server", "b", 2);
        b["name"] = json!("b");
        b["path"] = json!("src/lib.rs");
        let merged = compose_tool_results(
            "read_symbols",
            &json!({"symbols":[a],"not_found":["b","missing"],"truncated":false}),
            &json!({"symbols":[b],"not_found":["a","missing"],"truncated":true,"dropped":["d"],"budget_exceeded_by_first_symbol":{"requested_tokens":1,"actual_tokens":8}}),
            &maps,
        );
        assert_eq!(merged["symbols"].as_array().unwrap().len(), 2);
        assert_eq!(merged["not_found"], json!(["missing"]));
        assert_eq!(merged["truncated"], true);
        assert_eq!(merged["dropped"], json!(["d"]));
        assert!(merged.get("results").is_none());
        assert!(merged.get("budget_exceeded_by_first_symbol").is_some());
    }

    #[test]
    fn summary_disposition_distinguishes_empty_misses_from_matched_budget_results() {
        let missing = json!({"level":"symbol","summaries":[],"returned":0,"total":0,"note":"no symbol matched target"});
        let found = json!({"level":"symbol","summaries":[{"text":"remote summary"}],"returned":1,"total":1});
        let budget = json!({"summaries":[],"returned":0,"total":3,"truncated_by_budget":true});
        assert_eq!(
            lookup_disposition("get_summary", &missing),
            LookupDisposition::Missing
        );
        assert_eq!(
            lookup_disposition("get_summary", &found),
            LookupDisposition::Found
        );
        assert_eq!(
            lookup_disposition("get_summary", &budget),
            LookupDisposition::Found
        );
        let maps = VaultMappings::new();
        assert_eq!(
            compose_tool_results("get_summary", &missing, &found, &maps),
            found
        );
        assert_eq!(
            compose_tool_results("get_summary", &budget, &found, &maps),
            budget
        );
        assert_eq!(
            compose_tool_results("get_summary", &missing, &missing, &maps),
            missing
        );
        for malformed in [
            json!({"summary":"unknown schema"}),
            json!({"summaries":[],"total":0}),
            json!({"summaries":[{}],"returned":1,"total":0}),
            json!({"summaries":[],"returned":0,"total":0,"error":"failed"}),
            json!({"status":"unsupported","summaries":[],"returned":0,"total":0}),
        ] {
            assert_eq!(
                lookup_disposition("get_summary", &malformed),
                LookupDisposition::Invalid
            );
            assert_eq!(
                compose_tool_results("get_summary", &malformed, &found, &maps),
                malformed
            );
        }
    }

    #[test]
    fn read_symbols_uses_peer_dispositions_for_qualified_and_budget_omitted_targets() {
        let maps = VaultMappings::new();
        for target in [
            "controllers/index.js::app",
            "wsgi::app",
            "Class::method",
            "api.py::Class::method",
            "src/owner.rs",
            "budget-dropped",
        ] {
            let local = json!({"status":"not_found","symbols":[],"not_found":[target,"absent"],"did_you_mean":["old suggestion"],"did_you_mean_by_target":{(target):["old suggestion"]}});
            // Resolution proof is the explicit disposition, independent of
            // whether a window was returned or budget-omitted.
            for dropped in [false, true] {
                let server = json!({"symbols":if dropped {json!([])} else {json!([{"uid":"sym:remote","name":"app","path":"src/controllers/index.js"}])},"not_found":["absent"],"dropped":if dropped {json!(["sym:remote"])} else {json!([])},"truncated":dropped});
                let merged = compose_tool_results("read_symbols", &local, &server, &maps);
                assert_eq!(merged["not_found"], json!(["absent"]), "{target}: {merged}");
                assert!(merged["did_you_mean_by_target"].get(target).is_none());
                if dropped {
                    assert_eq!(merged["dropped"], json!(["sym:remote"]));
                }
            }
        }
        let typed_miss = json!({"status":"not_found","message":"no target"});
        let explicit = json!({"symbols":[],"not_found":["qualified::target"]});
        let merged = compose_tool_results("read_symbols", &typed_miss, &explicit, &maps);
        assert_eq!(merged["not_found"], json!(["qualified::target"]));
        let malformed = json!({"symbols":[],"not_found":[42]});
        assert_eq!(
            compose_tool_results("read_symbols", &explicit, &malformed, &maps)["not_found"],
            json!(["qualified::target"])
        );
        let dropped =
            json!({"symbols":[],"not_found":[],"dropped":["uid:resolved"],"truncated":true});
        let local = json!({"status":"not_found","symbols":[],"not_found":["target"],"did_you_mean":["old"]});
        let merged = compose_tool_results("read_symbols", &local, &dropped, &maps);
        assert_eq!(merged["not_found"], json!([]));
        assert_eq!(merged["did_you_mean"], json!([]));
        assert!(merged.get("status").is_none());
    }

    #[test]
    fn regex_fanout_retains_both_plans_and_aggregates_tier_work() {
        let clean = json!({"results":[{"uid":"local"}],"truncated":false,"scanned_fallback":false,"stale_index":false,"ready_scopes":2,"dirty_scopes":0,"error_scopes":0,"posting_hits":4,"hydrated_candidates":3,"scanned_candidates":0,"timings":{"planning_ms":1,"hydration_ms":2,"verification_ms":3,"total_ms":6},"truncation_reason":null,"note":"local clean"});
        let dirty = json!({"results":[{"uid":"remote"}],"truncated":true,"scanned_fallback":true,"stale_index":true,"ready_scopes":0,"dirty_scopes":3,"error_scopes":1,"posting_hits":0,"hydrated_candidates":0,"scanned_candidates":9,"timings":{"planning_ms":2,"hydration_ms":0,"verification_ms":4,"total_ms":6},"truncation_reason":"deadline","note":"dirty fallback"});
        for (local, server) in [(&clean, &dirty), (&dirty, &clean)] {
            let result = compose_fanout_results("regex_search", local, server);
            assert_eq!(result["results"].as_array().unwrap().len(), 2);
            for flag in ["truncated", "scanned_fallback", "stale_index"] {
                assert_eq!(result[flag], true);
            }
            assert_eq!(result["dirty_scopes"], 3);
            assert_eq!(result["error_scopes"], 1);
            assert_eq!(result["scanned_candidates"], 9);
            assert_eq!(result["timings"]["total_ms"], 12);
            assert_eq!(result["truncation_reason"], "deadline");
            assert!(result["note"].as_str().unwrap().contains("dirty fallback"));
            assert!(result["note"].as_str().unwrap().contains("local clean"));
            assert!(
                result["note"]
                    .as_str()
                    .unwrap()
                    .contains("tier-scope visits")
            );
            assert!(result["planner_work"]["tiers"]["server"].is_object());
        }
    }

    #[test]
    fn the_three_stale_repos_populations_stay_distinct() {
        // Population (1) is what this crate owns. Pin its location and the
        // shape of its values, so moving it out of `_meta` or switching it to
        // UIDs fails here rather than silently in a consumer.
        let mut value = json!({"results": []});
        set_stale_repos(&mut value, &["github.com/acme/api".to_string()]);
        assert_eq!(
            value["_meta"]["stale_repos"][0], "github.com/acme/api",
            "federation staleness lives under `_meta` and carries upstream repo identifiers"
        );
        assert!(
            value.get("stale_repos").is_none(),
            "it must NOT also appear at the top level, where it would collide with \
             the generation-stale and behind-HEAD populations"
        );
    }

    use super::*;
    use nestweaver_schema::uid::{
        canonical_symbol_id, note_uid, repo_uid, symbol_uid, tag_uid, vault_uid,
    };
    use serde_json::json;

    #[test]
    fn concat_fanout_appends_rows_without_dropping() {
        // regex_search-shaped: rows must concatenate, not symbol-dedupe (which would drop rows
        // that share a scope hash). Same-uid rows from both sides are preserved.
        let local = json!({ "results": [{ "uid": "a", "line": 1 }, { "uid": "b", "line": 2 }], "truncated": false });
        let server = json!({ "results": [{ "uid": "a", "line": 9 }, { "uid": "c", "line": 3 }] });
        let merged = concat_fanout(&local, &server);
        let rows = merged["results"].as_array().unwrap();
        assert_eq!(rows.len(), 4, "all rows preserved, none deduped");
        // Scalar field keeps local value.
        assert_eq!(merged["truncated"], json!(false));

        // count_patterns-shaped: per-pattern rows from both sides are kept.
        let l = json!({ "patterns": [{ "pattern": "foo", "total_matches": 2 }] });
        let s = json!({ "patterns": [{ "pattern": "foo", "total_matches": 5 }] });
        let m = concat_fanout(&l, &s);
        assert_eq!(m["patterns"].as_array().unwrap().len(), 2);

        // A field only on the server side is carried over.
        let m2 = concat_fanout(
            &json!({ "results": [] }),
            &json!({ "results": [], "extra": 7 }),
        );
        assert_eq!(m2["extra"], json!(7));
    }

    #[test]
    fn concat_fanout_ors_truncation_flags() {
        // If the SERVER truncated its half, the combined result is truncated even
        // though the local side reported complete — otherwise a consumer trusts a
        // false "complete" signal.
        let local = json!({ "results": [], "truncated": false });
        let server = json!({ "results": [], "truncated": true });
        assert_eq!(concat_fanout(&local, &server)["truncated"], json!(true));
        // Neither truncated → stays false.
        let l2 = json!({ "results": [], "truncated": false });
        let s2 = json!({ "results": [], "truncated": false });
        assert_eq!(concat_fanout(&l2, &s2)["truncated"], json!(false));
    }

    /// `nestweaver context` was BROKEN for anyone with an upstream configured.
    /// `merge_structured_results` rebuilds its envelope key by key, and
    /// `cross_repo_links` was not among the keys re-added — but it is a
    /// REQUIRED field of `ContextResult`, so the CLI's `serde_json::from_value`
    /// failed outright the moment both tiers answered. Single-tier users never
    /// saw it, because the merge path is only taken when both succeed.
    #[test]
    fn cross_repo_links_survive_a_two_tier_merge() {
        let local = serde_json::json!({
            "seeds": [], "connected": [],
            "cross_repo_links": [{ "package": "serde", "link_type": "dependency", "confidence": 0.5 }],
        });
        let server = serde_json::json!({
            "seeds": [], "connected": [],
            "cross_repo_links": [{ "package": "tokio", "link_type": "dependency", "confidence": 0.9 }],
        });

        let merged = merge_structured_results(&local, &server);
        let links = merged["cross_repo_links"]
            .as_array()
            .expect("must be present");

        assert_eq!(links.len(), 2, "the union of both tiers, got {links:?}");
        let packages: Vec<&str> = links
            .iter()
            .filter_map(|l| l.get("package").and_then(|v| v.as_str()))
            .collect();
        assert!(packages.contains(&"serde") && packages.contains(&"tokio"));
    }

    /// The same dependency seen by both tiers is ONE link, and the stronger of
    /// two independent estimates is the better one to report. Without this, a
    /// federated caller sees every shared dependency twice.
    #[test]
    fn a_link_both_tiers_report_is_deduplicated_at_the_higher_confidence() {
        let local = serde_json::json!({
            "seeds": [], "connected": [],
            "cross_repo_links": [{ "package": "serde", "link_type": "dependency", "confidence": 0.4 }],
        });
        let server = serde_json::json!({
            "seeds": [], "connected": [],
            "cross_repo_links": [{ "package": "serde", "link_type": "dependency", "confidence": 0.8 }],
        });

        let merged = merge_structured_results(&local, &server);
        let links = merged["cross_repo_links"].as_array().unwrap();

        assert_eq!(links.len(), 1, "one dependency, one link");
        assert_eq!(links[0]["confidence"], serde_json::json!(0.8));
    }

    /// Present-but-empty is not the same as absent to a required field.
    #[test]
    fn an_empty_cross_repo_links_stays_present_rather_than_vanishing() {
        let local = serde_json::json!({ "seeds": [], "connected": [], "cross_repo_links": [] });
        let server = serde_json::json!({ "seeds": [], "connected": [], "cross_repo_links": [] });

        let merged = merge_structured_results(&local, &server);

        assert_eq!(merged["cross_repo_links"], serde_json::json!([]));
    }

    /// nw-113: the merged `module_owners_omitted` is the larger tier's count.
    #[test]
    fn module_owners_omitted_survives_the_merge_as_the_larger_count() {
        let local = serde_json::json!({ "seeds": [], "connected": [], "module_owners_omitted": 4 });
        let server =
            serde_json::json!({ "seeds": [], "connected": [], "module_owners_omitted": 9 });
        let merged = merge_structured_results(&local, &server);
        assert_eq!(merged["module_owners_omitted"], 9, "{merged}");
    }

    /// nw-113: the merge re-applies the owner cap. Owners rank after every
    /// real node, at most three survive, and `module_owners_omitted` counts
    /// the ones the cap dropped plus the larger tier's own count.
    #[test]
    fn merged_context_recaps_module_owners() {
        let owner = |path: &str| {
            serde_json::json!({
                "uid": nestweaver_schema::symbol_uid("repo:r", path, nestweaver_schema::MODULE_OWNER_NAME, 1),
                "name": format!("{path}::<module>"),
                "relevance": 0.9,
            })
        };
        let real = serde_json::json!({ "uid": "sym:real", "name": "real", "relevance": 0.1 });
        let local = serde_json::json!({
            "seeds": [],
            "connected": [owner("a.js"), owner("b.js"), owner("c.js"), real],
            "total": 4,
            "module_owners_omitted": 1,
        });
        let server = serde_json::json!({
            "seeds": [],
            "connected": [owner("d.js"), owner("e.js"), owner("f.js")],
            "total": 3,
            "module_owners_omitted": 2,
        });
        let merged = merge_structured_results(&local, &server);
        let names: Vec<&str> = merged["connected"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["name"].as_str())
            .collect();
        assert_eq!(names.len(), 4, "{names:?}");
        assert_eq!(names[0], "real", "owners rank last: {names:?}");
        assert!(
            names[1..].iter().all(|n| n.ends_with("::<module>")),
            "{names:?}"
        );
        assert_eq!(merged["module_owners_omitted"], 3 + 2, "{merged}");
        assert_eq!(
            merged["total"], 4,
            "dropped owners leave the total: {merged}"
        );
        assert_ne!(merged["truncated"], true, "{merged}");
    }

    /// `rrf_merge` DEDUPLICATES, so summing the tiers overcounts by exactly the
    /// overlap. These two describe the arrays the caller is holding, unlike the
    /// additive token accounting, which describes work each tier did.
    #[test]
    fn counts_describe_the_merged_payload_not_the_sum_of_tiers() {
        let node = |uid: &str| serde_json::json!({ "uid": uid, "name": uid, "relevance": 1.0 });
        let local = serde_json::json!({
            "seeds": [node("sym:a")],
            "connected": [node("sym:shared"), node("sym:local_only")],
            "connected_count": 2, "seeds_resolved": 1,
        });
        let server = serde_json::json!({
            "seeds": [],
            "connected": [node("sym:shared")],
            "connected_count": 1, "seeds_resolved": 0,
        });

        let merged = merge_structured_results(&local, &server);

        let actual = merged["connected"].as_array().unwrap().len();
        assert_eq!(
            merged["connected_count"].as_u64().unwrap() as usize,
            actual,
            "connected_count must equal the array it describes, not 2 + 1"
        );
        assert_eq!(
            merged["seeds_resolved"].as_u64().unwrap() as usize,
            merged["seeds"].as_array().unwrap().len()
        );
    }

    /// Each tier caps at the SAME requested limit independently, so a merge of
    /// two capped tiers returns up to 2x the cap unless it is reapplied. A
    /// caller asking for 1 could receive 2; an omitted limit could return 1000
    /// against a documented default of 500.
    #[test]
    fn the_requested_limit_is_reapplied_after_merging_both_tiers() {
        let node = |uid: &str| serde_json::json!({ "uid": uid, "name": uid, "relevance": 1.0 });
        let local = serde_json::json!({
            "seeds": [], "connected": [node("sym:a")],
            "limit": 1, "truncated": true, "connected_count": 1,
        });
        let server = serde_json::json!({
            "seeds": [], "connected": [node("sym:b")],
            "limit": 1, "truncated": true, "connected_count": 1,
        });

        let merged = merge_structured_results(&local, &server);

        assert_eq!(
            merged["connected"].as_array().unwrap().len(),
            1,
            "a limit of 1 must return 1, not one row per tier"
        );
        assert_eq!(merged["limit"], serde_json::json!(1));
        assert_eq!(merged["truncated"], serde_json::json!(true));
        assert_eq!(
            merged["connected_count"],
            serde_json::json!(1),
            "the count must describe the post-cap array"
        );
    }

    /// The counterweight: a merge that fits under the cap must NOT be reported
    /// as truncated, or every federated call would claim to be lossy.
    #[test]
    fn a_merge_that_fits_is_not_reported_as_truncated() {
        let node = |uid: &str| serde_json::json!({ "uid": uid, "name": uid, "relevance": 1.0 });
        let local = serde_json::json!({
            "seeds": [], "connected": [node("sym:a")], "limit": 500, "truncated": false,
        });
        let server = serde_json::json!({
            "seeds": [], "connected": [node("sym:b")], "limit": 500, "truncated": false,
        });

        let merged = merge_structured_results(&local, &server);

        assert_eq!(merged["connected"].as_array().unwrap().len(), 2);
        assert_eq!(merged["truncated"], serde_json::json!(false));
    }

    /// One tier truncating means the MERGED answer is short of the total, even
    /// if the merge itself fit under the cap.
    #[test]
    fn a_tier_that_truncated_makes_the_merge_truncated() {
        let node = |uid: &str| serde_json::json!({ "uid": uid, "name": uid, "relevance": 1.0 });
        let local = serde_json::json!({
            "seeds": [], "connected": [node("sym:a")], "limit": 500, "truncated": true,
        });
        let server = serde_json::json!({
            "seeds": [], "connected": [node("sym:b")], "limit": 500, "truncated": false,
        });

        let merged = merge_structured_results(&local, &server);

        assert_eq!(merged["truncated"], serde_json::json!(true));
    }

    /// The CLASS guard, not the instance. This envelope is rebuilt key by key,
    /// so any field a tool adds later is dropped SILENTLY — which is exactly how
    /// `cross_repo_links` broke `nestweaver context` without a single test
    /// noticing. A new key must either survive the merge or be added to the
    /// intentionally-dropped list here, deliberately and with a reason.
    #[test]
    fn no_local_field_is_dropped_without_being_declared_intentional() {
        // Per-tier bookkeeping that is meaningless after a merge.
        const INTENTIONALLY_DROPPED: &[&str] = &["_meta"];

        let local = serde_json::json!({
            "seeds": [], "connected": [], "cross_repo_links": [],
            "unresolved_seeds": ["ghost"], "expansion_terms": ["term"],
            "seeds_expanded": 1, "tokens_used": 10, "token_budget": 100,
            "project": "p", "project_uid": "proj:p", "external_refs": [],
            "seeds_resolved": 0, "connected_count": 0,
            "limit": 500, "truncated": false,
            "semantic_applied": true, "degraded_components": [],
            "_meta": { "sources": ["local"] },
        });
        let server = serde_json::json!({ "seeds": [], "connected": [] });

        let merged = merge_structured_results(&local, &server);

        let dropped: Vec<&String> = local
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| !INTENTIONALLY_DROPPED.contains(&key.as_str()))
            .filter(|key| merged.get(key.as_str()).is_none())
            .collect();

        assert!(
            dropped.is_empty(),
            "these fields vanished in the merge: {dropped:?} — carry them through \
             merge_structured_results, or add them to INTENTIONALLY_DROPPED with a reason"
        );
    }

    #[test]
    fn merge_structured_sums_token_accounting() {
        // tokens_used / seeds_expanded / token_budget must reflect BOTH tiers,
        // since `connected` is the merge of both.
        let local = json!({
            "connected": [{ "uid": "a" }],
            "seeds": [], "tokens_used": 100, "token_budget": 1000, "seeds_expanded": 2,
            "project": "p",
        });
        let server = json!({
            "connected": [{ "uid": "b" }],
            "seeds": [], "tokens_used": 40, "token_budget": 1000, "seeds_expanded": 3,
        });
        let m = merge_structured_results(&local, &server);
        assert_eq!(
            m["tokens_used"],
            json!(140),
            "tokens_used must sum both tiers"
        );
        assert_eq!(m["seeds_expanded"], json!(5));
        assert_eq!(m["token_budget"], json!(2000));
        // Header stays local.
        assert_eq!(m["project"], json!("p"));
    }

    // ── Result helper tests ───────────────────────────────────────

    #[test]
    fn count_results_bare_array() {
        let v = json!([1, 2, 3]);
        assert_eq!(count_results(&v), 3);
    }

    #[test]
    fn count_results_envelope() {
        let v = json!({"results": [1, 2, 3, 4, 5]});
        assert_eq!(count_results(&v), 5);
    }

    #[test]
    fn count_results_items_envelope() {
        let v = json!({"items": [1, 2]});
        assert_eq!(count_results(&v), 2);
    }

    #[test]
    fn count_results_single_object() {
        let v = json!({"name": "foo"});
        assert_eq!(count_results(&v), 1);
    }

    #[test]
    fn count_results_structured_connected() {
        // brain_context / project_context return a structured object whose real
        // payload is the `connected` array. Fallback must count that, not treat
        // the whole response as a single result (which would always trip the
        // server query and then mangle the merge).
        let v = json!({
            "seeds": ["x"],
            "connected": [{"name": "a"}, {"name": "b"}, {"name": "c"}],
        });
        assert_eq!(count_results(&v), 3);
    }

    #[test]
    fn merge_structured_results_preserves_connected_schema() {
        // Merging two structured responses must keep the structured schema
        // (top-level `connected`), not wrap both whole responses into a flat
        // `results` envelope. Regression guard for the fallback merge bug.
        let local = json!({
            "seeds": ["s"],
            "connected": [{"uid": "sym:1", "name": "a", "location": "a.rs"}],
        });
        let server = json!({
            "seeds": ["s"],
            "connected": [{"uid": "sym:2", "name": "b", "location": "b.rs"}],
        });
        let merged = merge_structured_results(&local, &server);
        assert!(
            merged.get("connected").and_then(|v| v.as_array()).is_some(),
            "merged response must retain the `connected` array; got: {merged}"
        );
        assert!(
            merged.get("results").is_none(),
            "structured merge must not flatten into a `results` envelope"
        );
        let connected = merged["connected"].as_array().unwrap();
        assert_eq!(
            connected.len(),
            2,
            "both repos' connected items should merge"
        );
        assert_eq!(merged["_meta"]["sources"][0], "local");
        assert_eq!(merged["_meta"]["sources"][1], "server");
    }

    #[test]
    fn set_stale_repos_populates_meta() {
        let mut v = json!({"results": [], "_meta": {"sources": ["local", "server"]}});
        set_stale_repos(&mut v, &["github.com/acme/api".to_string()]);
        assert_eq!(v["_meta"]["stale_repos"][0], "github.com/acme/api");
    }

    #[test]
    fn set_stale_repos_creates_meta_when_missing() {
        let mut v = json!({"results": []});
        set_stale_repos(&mut v, &["r".to_string()]);
        assert_eq!(v["_meta"]["stale_repos"][0], "r");
    }

    #[test]
    fn count_results_null() {
        assert_eq!(count_results(&Value::Null), 0);
    }

    #[test]
    fn extract_items_from_results_key() {
        let v = json!({"results": [{"a": 1}, {"b": 2}]});
        let items = extract_result_items(&v);
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn extract_items_from_bare_array() {
        let v = json!([{"a": 1}]);
        let items = extract_result_items(&v);
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn extract_items_from_single_object() {
        let v = json!({"name": "foo", "file": "bar.rs"});
        let items = extract_result_items(&v);
        assert_eq!(items.len(), 1);
    }

    // ── nw-898 / nw-901 / nw-902 / nw-903 regressions ───────────────

    fn vault_row_uids(instance: &str, root: &str, rel: &str) -> (String, String) {
        let vault = nestweaver_schema::uid::vault_uid(instance, root);
        (vault.clone(), nestweaver_schema::uid::note_uid(&vault, rel))
    }

    fn search_response(results: Vec<Value>) -> Value {
        complete_search_response("zebra", results)
    }

    /// nw-901: a tag present on both tiers is ONE row and the total stays
    /// an exact union (tag rows carry kind "tag", which used to be unkeyed).
    #[test]
    fn brain_search_tag_rows_dedup_and_keep_eq() {
        let tag = |instance: &str, root: &str| {
            let vault = nestweaver_schema::uid::vault_uid(instance, root);
            json!({
                "uid": nestweaver_schema::uid::tag_uid(&vault, "zebra"),
                "kind": "tag", "title": "zebra", "location": null,
            })
        };
        // Same vault hash on both tiers (the nw-901 repro); the instance differs.
        let local = search_response(vec![tag("local", "/shared/vault")]);
        let server = search_response(vec![tag("srv", "/shared/vault")]);
        let mappings = VaultMappings::from([(
            nestweaver_schema::uid::vault_uid("local", "/shared/vault"),
            nestweaver_schema::uid::vault_uid("srv", "/shared/vault"),
        )]);
        let merged = merge_json_results_with_vault_mappings(&local, &server, &mappings);
        assert_eq!(merged["results"].as_array().unwrap().len(), 1, "{merged}");
        assert_eq!(merged["total_matches"], 1, "{merged}");
        assert_eq!(merged["total_matches_relation"], "eq", "{merged}");
        assert_eq!(merged["truncated"], false, "{merged}");
    }

    /// nw-999: a capitalised `Note` row is the same entity as its `note` twin.
    #[test]
    fn brain_search_capitalised_note_kind_dedups_against_its_twin() {
        let note = |kind: &str, title: &str, rel: &str| {
            let (_, uid) = vault_row_uids("local", "/shared/vault", rel);
            json!({"uid": uid, "kind": kind, "title": title, "location": rel})
        };
        let local = search_response(vec![note("note", "Alpha", "a.md")]);
        let server = search_response(vec![note("Note", "Alpha", "a.md")]);
        let merged = merge_json_results(&local, &server);
        assert_eq!(merged["results"].as_array().unwrap().len(), 1, "{merged}");
        assert_eq!(merged["total_matches"], 1, "{merged}");
        assert_eq!(merged["total_matches_relation"], "eq", "{merged}");

        // Counterweight: distinct notes `Note x` and `note y` both survive.
        let local = search_response(vec![note("note", "Beta", "y.md")]);
        let server = search_response(vec![note("Note", "Alpha", "x.md")]);
        let merged = merge_json_results(&local, &server);
        assert_eq!(merged["results"].as_array().unwrap().len(), 2, "{merged}");
    }

    /// nw-902: the same vault indexed at two different root paths reconciles:
    /// notes dedup and the exact total is the distinct count, not 2x.
    #[test]
    fn brain_search_notes_reconcile_across_vault_root_paths() {
        let note = |instance: &str, root: &str, rel: &str, title: &str| {
            let (_, uid) = vault_row_uids(instance, root, rel);
            json!({"uid": uid, "kind": "note", "title": title, "location": rel})
        };
        let local = search_response(vec![
            note("local", "/laptop/vault", "a.md", "Alpha"),
            note("local", "/laptop/vault", "b.md", "Beta"),
        ]);
        let server = search_response(vec![
            note("srv", "/srv/clone", "a.md", "Alpha"),
            note("srv", "/srv/clone", "b.md", "Beta"),
            note("srv", "/srv/clone", "c.md", "Gamma"),
        ]);
        let mappings = VaultMappings::from([(
            nestweaver_schema::uid::vault_uid("local", "/laptop/vault"),
            nestweaver_schema::uid::vault_uid("srv", "/srv/clone"),
        )]);
        let merged = merge_json_results_with_vault_mappings(&local, &server, &mappings);
        assert_eq!(merged["results"].as_array().unwrap().len(), 3, "{merged}");
        assert_eq!(merged["total_matches"], 3, "{merged}");
        assert_eq!(merged["total_matches_relation"], "eq", "{merged}");
    }

    /// nw-902 false-merge guard: the same README.md/"README" in two DIFFERENT
    /// vaults (a single agreeing note, no section match) is two rows and the
    /// total is only a lower bound, never an exact count.
    #[test]
    fn brain_search_single_agreeing_note_is_not_merged_or_called_exact() {
        let note = |instance: &str, root: &str| {
            let (_, uid) = vault_row_uids(instance, root, "README.md");
            json!({"uid": uid, "kind": "note", "title": "README", "location": "README.md"})
        };
        let merged = merge_json_results(
            &search_response(vec![note("local", "/laptop/a")]),
            &search_response(vec![note("srv", "/srv/b")]),
        );
        assert_eq!(merged["results"].as_array().unwrap().len(), 2, "{merged}");
        assert_eq!(merged["total_matches_relation"], "gte", "{merged}");
        assert_eq!(merged["truncated"], true, "{merged}");
    }

    /// nw-902 limit: a tier holding two vaults with the same relative path
    /// keeps them distinct and is NOT reconciled across tiers (a duplicate,
    /// never a dropped note).
    #[test]
    fn brain_search_same_path_in_two_vaults_of_one_tier_stays_distinct() {
        let note = |instance: &str, root: &str| {
            let (_, uid) = vault_row_uids(instance, root, "README.md");
            json!({"uid": uid, "kind": "note", "title": "README", "location": "README.md"})
        };
        let local = search_response(vec![
            note("local", "/laptop/vault-a"),
            note("local", "/laptop/vault-b"),
        ]);
        let server = search_response(vec![note("srv", "/srv/clone")]);
        let merged = merge_json_results(&local, &server);
        assert_eq!(merged["results"].as_array().unwrap().len(), 3, "{merged}");
        assert_eq!(merged["total_matches_relation"], "gte", "{merged}");
    }

    #[test]
    fn template_notes_remain_uncertain_until_explicitly_bound() {
        let row = |instance: &str, rel: &str| json!({"uid": nestweaver_schema::uid::note_uid(&nestweaver_schema::uid::vault_uid(instance, "/vault"), rel), "kind": "note", "title": "Template"});
        let local = search_response(vec![row("local", "a.md"), row("local", "b.md")]);
        let server = search_response(vec![row("remote", "a.md"), row("remote", "b.md")]);
        let separate = merge_json_results(&local, &server);
        assert_eq!(separate["returned_matches"], 4);
        assert_eq!(separate["total_matches_relation"], "gte");
        assert_eq!(
            separate["total_matches"], 2,
            "unmapped copies cannot prove four distinct logical notes"
        );
        let mappings = VaultMappings::from([(
            nestweaver_schema::uid::vault_uid("local", "/vault"),
            nestweaver_schema::uid::vault_uid("remote", "/vault"),
        )]);
        let bound = merge_json_results_with_vault_mappings(&local, &server, &mappings);
        assert_eq!(bound["returned_matches"], 2);
        assert_eq!(bound["total_matches_relation"], "eq");
        let one_local = search_response(vec![row("local", "a.md")]);
        let one_server = search_response(vec![row("remote", "a.md")]);
        let one = merge_json_results_with_vault_mappings(&one_local, &one_server, &mappings);
        assert_eq!(one["returned_matches"], 1);
        assert_eq!(one["total_matches_relation"], "eq");
        let seed_local = json!({"seeds":[row("local", "a.md")],"connected":[],"seeds_truncated":false,"seeds_expanded":1});
        let seed_server = json!({"seeds":[row("remote", "a.md")],"connected":[],"seeds_truncated":false,"seeds_expanded":1});
        let seeds =
            merge_structured_results_with_vault_mappings(&seed_local, &seed_server, &mappings);
        assert_eq!(seeds["seeds"].as_array().unwrap().len(), 1);
        assert_eq!(seeds["seeds_expanded"], 1);
    }

    fn vault_entities(instance: &str, root: &str) -> Vec<Value> {
        let vault = nestweaver_schema::uid::vault_uid(instance, root);
        let note = nestweaver_schema::uid::note_uid(&vault, "zebra.md");
        let other = nestweaver_schema::uid::note_uid(&vault, "other.md");
        vec![
            json!({"uid": note, "kind": "note", "title": "Shared Zebra Note"}),
            json!({
                "uid": nestweaver_schema::uid::heading_uid(&note, "shared-zebra-note", 1),
                "kind": "heading", "title": "Shared Zebra Note",
            }),
            json!({
                "uid": nestweaver_schema::uid::section_uid(&note, 3, "abc123"),
                "kind": "section", "title": "Shared Zebra Note",
            }),
            json!({
                "uid": nestweaver_schema::uid::section_uid(&other, 3, "def456"),
                "kind": "section", "title": "Shared Zebra Note",
            }),
        ]
    }

    /// nw-898 + nw-902: four distinct entities that share a title (and have no
    /// location) are all kept, and the same four on the other tier (different
    /// instance and vault root) coalesce to exactly four rows.
    #[test]
    fn context_merge_keeps_distinct_entities_and_dedups_across_tiers() {
        let local = json!({"seeds": [], "connected": vault_entities("local", "/laptop/v")});
        let server = json!({"seeds": [], "connected": vault_entities("srv", "/srv/c")});
        let mappings = VaultMappings::from([(
            nestweaver_schema::uid::vault_uid("local", "/laptop/v"),
            nestweaver_schema::uid::vault_uid("srv", "/srv/c"),
        )]);
        let merged = merge_structured_results_with_vault_mappings(&local, &server, &mappings);
        let connected = merged["connected"].as_array().unwrap();
        assert_eq!(connected.len(), 4, "{merged}");
        assert!(
            connected.iter().all(|r| r["_provenance"] == "both"),
            "{merged}"
        );

        // One tier alone loses nothing either.
        let alone = merge_structured_results(&local, &json!({"seeds": [], "connected": []}));
        assert_eq!(alone["connected"].as_array().unwrap().len(), 4, "{alone}");
    }

    fn sym(instance: &str, name: &str, line: u32) -> Value {
        let repo = nestweaver_schema::uid::repo_uid(instance, "https://example.com/acme/api.git");
        json!({
            "uid": nestweaver_schema::uid::symbol_uid(&repo, "src/lib.rs", name, line),
            "name": name,
        })
    }

    /// nw-903 (repro): one symbol on both tiers, each tier complete -> the
    /// merged total is the union (1), not the sum (2); no false truncation.
    #[test]
    fn context_total_of_overlapping_complete_tiers_is_the_union() {
        let local = json!({
            "seeds": [], "connected": [sym("local", "f", 3)], "total": 1,
            "limit": 500, "truncated": false, "truncated_by": null,
            "seeds_expanded": 1,
        });
        let server = json!({
            "seeds": [], "connected": [sym("srv", "f", 3)], "total": 1,
            "limit": 500, "truncated": false, "truncated_by": null,
            "seeds_expanded": 1,
        });
        let merged = merge_structured_results(&local, &server);
        assert_eq!(merged["connected"].as_array().unwrap().len(), 1, "{merged}");
        assert_eq!(merged["total"], 1, "{merged}");
        assert_eq!(merged["truncated"], false, "{merged}");
        assert!(merged["truncated_by"].is_null(), "{merged}");
    }

    /// nw-903: when a tier was itself truncated its total is only a lower
    /// bound, so the merge reports the larger bound (never the sum) and stays
    /// truncated.
    #[test]
    fn context_total_with_a_truncated_tier_is_a_lower_bound_not_a_sum() {
        let local = json!({
            "seeds": [], "connected": [sym("local", "f", 3)], "total": 40,
            "truncated": true, "truncated_by": "limit",
        });
        let server = json!({
            "seeds": [], "connected": [sym("srv", "f", 3)], "total": 30,
            "truncated": false, "truncated_by": null,
        });
        let merged = merge_structured_results(&local, &server);
        assert_eq!(merged["total"], 40, "{merged}");
        assert_eq!(merged["truncated"], true, "{merged}");
    }

    /// nw-903: rows that cannot be proven unique (raw, non-canonical uids)
    /// never yield an exact union. The tier is complete by its own counts, so
    /// an exact merge would report total 1 / not truncated; the lower-bound
    /// path is distinguishable because the tier total exceeds its rows.
    #[test]
    fn context_total_of_unproven_rows_is_a_lower_bound() {
        let local = json!({
            "seeds": [], "connected": [{"name": "a", "uid": "sym:x"}], "total": 5,
            "truncated": true,
        });
        let server = json!({"seeds": [], "connected": [{"name": "b", "uid": "sym:y"}], "total": 1});
        let merged = merge_structured_results(&local, &server);
        assert_eq!(merged["total"], 5, "{merged}");
        assert_eq!(merged["truncated"], true, "{merged}");
        // Even when both tiers look complete, raw-uid rows never prove an
        // exact total: the (identical) rows merge to 1, total stays 1 as a
        // lower bound and nothing is flagged truncated.
        let same = json!({"seeds": [], "connected": [{"name": "a", "uid": "sym:x"}], "total": 1});
        let merged = merge_structured_results(&same, &same);
        assert_eq!(merged["connected"].as_array().unwrap().len(), 1, "{merged}");
        assert_eq!(merged["total"], 1, "{merged}");
    }

    /// nw-903 regression: a really truncated tier (total 900, 500 rows) stays a
    /// truncated lower bound >= 900 next to a small complete tier.
    #[test]
    fn context_real_truncation_stays_flagged_in_the_merge() {
        let rows: Vec<Value> = (0..500)
            .map(|i| sym("local", &format!("f{i}"), i + 1))
            .collect();
        let local = json!({
            "seeds": [], "connected": rows, "total": 900,
            "truncated": true, "truncated_by": "limit", "limit": 500,
        });
        let server = json!({
            "seeds": [], "connected": [sym("srv", "g", 1)], "total": 1,
            "truncated": false, "truncated_by": null,
        });
        let merged = merge_structured_results(&local, &server);
        assert!(merged["total"].as_u64().unwrap() >= 900, "{merged}");
        assert_eq!(merged["truncated"], true, "{merged}");
    }

    /// nw-903: the same seed resolved on both tiers is one seed and counted once
    /// in `seeds_expanded` (both tiers report `seeds_truncated: false`);
    /// `tokens_used` stays additive (work done per tier).
    #[test]
    fn shared_seed_is_counted_once_in_seeds_expanded() {
        let local = json!({
            "seeds": [sym("local", "f", 3)], "connected": [], "seeds_truncated": false,
            "seeds_expanded": 1, "tokens_used": 10,
        });
        let server = json!({
            "seeds": [sym("srv", "f", 3)], "connected": [], "seeds_truncated": false,
            "seeds_expanded": 1, "tokens_used": 12,
        });
        let merged = merge_structured_results(&local, &server);
        assert_eq!(merged["seeds"].as_array().unwrap().len(), 1, "{merged}");
        assert_eq!(merged["seeds_expanded"], 1, "{merged}");
        assert_eq!(merged["tokens_used"], 22, "{merged}");

        // A tier that cut its seeds (or does not say) keeps the plain sum.
        let mut cut = server.clone();
        cut["seeds_truncated"] = json!(true);
        let merged = merge_structured_results(&local, &cut);
        assert_eq!(merged["seeds_expanded"], 2, "{merged}");
        let mut unknown = server.clone();
        unknown.as_object_mut().unwrap().remove("seeds_truncated");
        let merged = merge_structured_results(&local, &unknown);
        assert_eq!(merged["seeds_expanded"], 2, "{merged}");
    }

    /// nw-903: only a server seed matching a LOCAL seed is dropped; two
    /// distinct server seeds that share a key (same-scope overloads) survive.
    #[test]
    fn server_seeds_sharing_a_key_are_not_dropped_against_each_other() {
        let local =
            json!({"seeds": [], "connected": [], "seeds_truncated": false, "seeds_expanded": 0});
        let a = sym("srv", "f", 3);
        let b = sym("srv", "f", 3);
        let server = json!({
            "seeds": [a, b], "connected": [], "seeds_truncated": false, "seeds_expanded": 2,
        });
        let merged = merge_structured_results(&local, &server);
        assert_eq!(merged["seeds"].as_array().unwrap().len(), 2, "{merged}");
        assert_eq!(merged["seeds_expanded"], 2, "{merged}");
    }

    // ── Merge helpers test ────────────────────────────────────────

    /// nw-557 F2: an all-miss `read_symbols` sent upstream because local was
    /// "sparse" keeps its not-found envelope when the upstream missed too.
    /// Counterweight: an upstream hit is a found answer, with no status.
    #[test]
    fn merge_json_results_carries_a_miss_on_both_tiers() {
        let miss = json!({
            "status": "not_found", "error": "not found",
            "message": "no symbol found for any of 1 target(s): nope",
            "targets": ["nope"], "symbols": [], "not_found": ["nope"]
        });
        let merged = merge_json_results(&miss, &miss);
        assert_eq!(merged["status"], "not_found", "{merged}");
        assert_eq!(merged["error"], "not found");
        assert_eq!(merged["message"], miss["message"]);

        let hit = json!({"symbols": [{"uid": "sym:x", "name": "nope"}], "not_found": []});
        let merged = merge_json_results(&miss, &hit);
        assert!(merged.get("status").is_none(), "{merged}");
    }

    #[test]
    fn merge_json_results_deduplicates() {
        let local = json!([{
            "repo_url": "acme/api",
            "file_path": "src/lib.rs",
            "symbol_name": "init",
            "scope_chain": "api"
        }]);
        let server = json!([
            {
                "repo_url": "acme/api",
                "file_path": "src/lib.rs",
                "symbol_name": "init",
                "scope_chain": "api"
            },
            {
                "repo_url": "acme/billing",
                "file_path": "src/webhook.rs",
                "symbol_name": "handle",
                "scope_chain": "billing"
            }
        ]);

        let merged = merge_json_results(&local, &server);
        let results = merged["results"].as_array().unwrap();
        // init appears once (deduplicated), handle is new => 2 results
        assert_eq!(results.len(), 2);
        // Has _meta provenance
        assert!(merged["_meta"].is_object());
        let sources = merged["_meta"]["sources"].as_array().unwrap();
        assert!(sources.len() >= 2);
    }

    #[test]
    fn merge_json_results_empty_server() {
        let local = json!([{"name": "a"}]);
        let server = json!([]);
        let merged = merge_json_results(&local, &server);
        let results = merged["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
    }

    fn complete_search_response(query: &str, results: Vec<Value>) -> Value {
        let total = results.len();
        json!({
            "query": query,
            "engine": "bm25",
            "total_matches": total,
            "total_matches_relation": "eq",
            "returned_matches": total,
            "truncated": false,
            "results": results,
            "expansion_terms": [],
        })
    }

    fn symbol_search_uid(
        instance: &str,
        repo_url: &str,
        file_path: &str,
        name: &str,
        line: u32,
    ) -> String {
        symbol_uid(&repo_uid(instance, repo_url), file_path, name, line)
    }

    fn symbol_search_row(
        instance: &str,
        repo_url: &str,
        file_path: &str,
        name: &str,
        line: u32,
    ) -> Value {
        json!({
            "uid": symbol_search_uid(instance, repo_url, file_path, name, line),
            "canonical_id": canonical_symbol_id(repo_url, file_path, name, "module"),
            "kind": "Symbol/Function",
            "title": name,
            "location": format!("{file_path}:{line}")
        })
    }

    fn note_search_row(instance: &str, root_path: &str, rel_path: &str, title: &str) -> Value {
        json!({
            "uid": note_uid(&vault_uid(instance, root_path), rel_path),
            "kind": "note",
            "title": title
        })
    }

    fn tag_search_row(instance: &str, root_path: &str, tag: &str) -> Value {
        json!({
            "uid": tag_uid(&vault_uid(instance, root_path), tag),
            // nw-901: real tag rows carry kind "tag" (daemon `kind: "tag"`).
            "kind": "tag",
            "title": tag
        })
    }

    #[test]
    fn merge_json_results_reports_exact_union_for_disjoint_complete_searches() {
        let mut local = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "local",
                "https://github.com/acme/local",
                "src/local.rs",
                "local_needle",
                1,
            )],
        );
        local["expansion_terms"] = json!(["local", "common"]);
        let mut server = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "server",
                "https://github.com/acme/server",
                "src/server.rs",
                "server_needle",
                1,
            )],
        );
        server["expansion_terms"] = json!(["server", "common"]);

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["query"], "needle");
        assert_eq!(merged["engine"], "hybrid");
        assert_eq!(merged["total_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "eq");
        assert_eq!(merged["returned_matches"], 2);
        assert_eq!(merged["truncated"], false);
        assert_eq!(
            merged["expansion_terms"],
            json!(["local", "common", "server"])
        );
    }

    #[test]
    fn merge_json_results_reports_exact_union_for_overlapping_complete_searches() {
        let local_shared = symbol_search_row(
            "local-instance",
            "git@github.com:acme/shared.git",
            "src/shared.rs",
            "shared_needle",
            1,
        );
        let server_shared = symbol_search_row(
            "server-instance",
            "https://github.com/acme/shared",
            "src/shared.rs",
            "shared_needle",
            1,
        );
        let local = complete_search_response("needle", vec![local_shared]);
        let server = complete_search_response("needle", vec![server_shared]);

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 1);
        assert_eq!(merged["total_matches"], 1);
        assert_eq!(merged["total_matches_relation"], "eq");
        assert_eq!(merged["returned_matches"], 1);
        assert_eq!(merged["truncated"], false);
    }

    #[test]
    fn merge_json_results_uses_canonical_symbol_identity_across_line_shifts() {
        let local = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "local-instance",
                "https://github.com/acme/shared",
                "src/shared.rs",
                "shared_needle",
                7,
            )],
        );
        let server = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "server-instance",
                "git@github.com:acme/shared.git",
                "src/shared.rs",
                "shared_needle",
                42,
            )],
        );

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 1);
        assert_eq!(merged["total_matches"], 1);
        assert_eq!(merged["total_matches_relation"], "eq");
        assert_eq!(merged["returned_matches"], 1);
        assert_eq!(merged["truncated"], false);
    }

    #[test]
    fn merge_json_results_missing_symbol_canonical_id_stays_visible_but_unproven() {
        let mut local_row = symbol_search_row(
            "local-instance",
            "https://github.com/acme/shared",
            "src/shared.rs",
            "shared_needle",
            7,
        );
        let mut server_row = symbol_search_row(
            "server-instance",
            "git@github.com:acme/shared.git",
            "src/shared.rs",
            "shared_needle",
            7,
        );
        local_row.as_object_mut().unwrap().remove("canonical_id");
        server_row.as_object_mut().unwrap().remove("canonical_id");
        let local = complete_search_response("needle", vec![local_row]);
        let server = complete_search_response("needle", vec![server_row]);

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 2);
        assert_eq!(merged["returned_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(
            merged["total_matches"], 1,
            "rows without stable identity cannot inflate the proven lower bound"
        );
        assert_eq!(merged["truncated"], true);
    }

    #[test]
    fn merge_json_results_invalid_symbol_canonical_ids_stay_visible_but_unproven() {
        let repo_url = "https://github.com/acme/shared";
        let invalid_ids = [
            "not-a-canonical-id".to_string(),
            canonical_symbol_id(
                "https://github.com/acme/other",
                "src/shared.rs",
                "shared_needle",
                "module",
            ),
            canonical_symbol_id(repo_url, "src/other.rs", "shared_needle", "module"),
        ];

        for invalid_id in invalid_ids {
            let mut local_row = symbol_search_row(
                "local-instance",
                repo_url,
                "src/shared.rs",
                "shared_needle",
                7,
            );
            let mut server_row = symbol_search_row(
                "server-instance",
                repo_url,
                "src/shared.rs",
                "shared_needle",
                7,
            );
            local_row["canonical_id"] = json!(invalid_id);
            server_row["canonical_id"] = json!(invalid_id);
            let local = complete_search_response("needle", vec![local_row]);
            let server = complete_search_response("needle", vec![server_row]);

            let merged = merge_json_results(&local, &server);

            assert_eq!(
                merged["results"].as_array().unwrap().len(),
                2,
                "invalid canonical IDs must remain visible: {invalid_id}"
            );
            assert_eq!(merged["returned_matches"], 2);
            assert_eq!(merged["total_matches_relation"], "gte");
            assert_eq!(
                merged["total_matches"], 1,
                "invalid canonical IDs cannot inflate the proven lower bound: {invalid_id}"
            );
            assert_eq!(merged["truncated"], true);
        }
    }

    #[test]
    fn merge_json_results_reports_safe_lower_bound_when_one_search_is_truncated() {
        let local = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "local",
                "https://github.com/acme/local",
                "src/local.rs",
                "local_needle",
                1,
            )],
        );
        let server_row = symbol_search_row(
            "server",
            "https://github.com/acme/server",
            "src/server.rs",
            "server_needle",
            1,
        );
        let server = json!({
            "query": "needle",
            "engine": "bm25",
            "total_matches": 7,
            "total_matches_relation": "eq",
            "returned_matches": 1,
            "truncated": true,
            "results": [server_row],
            "expansion_terms": ["remote", "common"],
        });

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["total_matches"], 7);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(merged["returned_matches"], 2);
        assert_eq!(merged["truncated"], true);
        assert_eq!(merged["expansion_terms"], json!(["remote", "common"]));
    }

    #[test]
    fn merge_json_results_legacy_missing_relation_cannot_prove_exact_union() {
        let local = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "local",
                "https://github.com/acme/local",
                "src/local.rs",
                "local_needle",
                1,
            )],
        );
        let server = json!({
            "query": "needle",
            "engine": "bm25",
            "total_matches": 1,
            "returned_matches": 1,
            "truncated": true,
            "results": [symbol_search_row(
                "server",
                "https://github.com/acme/server",
                "src/server.rs",
                "server_needle",
                1,
            )],
        });

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(merged["truncated"], true);
    }

    #[test]
    fn merge_json_results_requires_complete_consistent_metadata_from_both_searches() {
        let keyed = |uid: &str| {
            json!({
                "uid": uid,
                "kind": "Symbol/Function",
                "title": "needle",
                "location": "src/lib.rs:1"
            })
        };
        let local_uid = symbol_search_uid(
            "local",
            "https://github.com/acme/local",
            "src/lib.rs",
            "needle",
            1,
        );
        let server_uid = symbol_search_uid(
            "server",
            "https://github.com/acme/server",
            "src/lib.rs",
            "needle",
            1,
        );
        let complete = complete_search_response("needle", vec![keyed(&local_uid)]);

        let missing = json!({
            "query": "needle",
            "engine": "bm25",
            "results": [keyed(&server_uid)],
        });
        assert_eq!(
            merge_json_results(&complete, &missing)["total_matches_relation"],
            "gte"
        );

        for invalid in [
            json!({
                "query": "needle",
                "engine": "bm25",
                "total_matches": -1,
                "total_matches_relation": "eq",
                "returned_matches": 1,
                "truncated": false,
                "results": [keyed(&server_uid)],
            }),
            json!({
                "query": "needle",
                "engine": "bm25",
                "total_matches": "1",
                "total_matches_relation": "eq",
                "returned_matches": 1,
                "truncated": false,
                "results": [keyed(&server_uid)],
            }),
            json!({
                "query": "needle",
                "engine": "bm25",
                "total_matches": 1,
                "total_matches_relation": "eq",
                "returned_matches": "1",
                "truncated": false,
                "results": [keyed(&server_uid)],
            }),
            json!({
                "query": "needle",
                "engine": "bm25",
                "total_matches": 1,
                "total_matches_relation": "eq",
                "returned_matches": 1,
                "truncated": "false",
                "results": [keyed(&server_uid)],
            }),
        ] {
            assert_eq!(
                merge_json_results(&complete, &invalid)["total_matches_relation"],
                "gte",
                "malformed metadata must never prove an exact union: {invalid}"
            );
        }
    }

    #[test]
    fn merge_json_results_rejects_truncated_or_row_count_inconsistent_exact_sources() {
        let local = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "local",
                "https://github.com/acme/local",
                "src/local.rs",
                "local",
                1,
            )],
        );
        let row = symbol_search_row(
            "server",
            "https://github.com/acme/server",
            "src/server.rs",
            "server",
            1,
        );
        let explicitly_truncated = json!({
            "query": "needle",
            "engine": "bm25",
            "total_matches": 1,
            "total_matches_relation": "eq",
            "returned_matches": 1,
            "truncated": true,
            "results": [row.clone()],
        });
        let wrong_actual_count = json!({
            "query": "needle",
            "engine": "bm25",
            "total_matches": 2,
            "total_matches_relation": "eq",
            "returned_matches": 2,
            "truncated": false,
            "results": [row],
        });

        assert_eq!(
            merge_json_results(&local, &explicitly_truncated)["total_matches_relation"],
            "gte"
        );
        assert_eq!(
            merge_json_results(&local, &wrong_actual_count)["total_matches_relation"],
            "gte"
        );
    }

    #[test]
    fn merge_json_results_inconsistent_metadata_cannot_inflate_the_lower_bound() {
        let local = complete_search_response("needle", Vec::new());
        let server_row = symbol_search_row(
            "server",
            "https://github.com/acme/server",
            "src/server.rs",
            "server",
            1,
        );
        let inconsistent = json!({
            "query": "needle",
            "engine": "bm25",
            "total_matches": 999,
            "total_matches_relation": "eq",
            "returned_matches": 999,
            "truncated": false,
            "results": [server_row],
        });

        let merged = merge_json_results(&local, &inconsistent);

        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(
            merged["total_matches"], 1,
            "internally inconsistent source totals are not trustworthy lower bounds"
        );
    }

    #[test]
    fn merge_json_results_rejects_noncanonical_or_kind_inconsistent_search_uids() {
        let valid_note = note_uid(&vault_uid("local", "/shared/vault"), "notes/needle.md");
        let valid_symbol = symbol_search_uid(
            "local",
            "https://github.com/acme/repo",
            "src/lib.rs",
            "needle",
            7,
        );
        for (uid, kind) in [
            // Missing, extra, and empty components.
            (
                "note:vlt:local:0123456789ab".to_string(),
                "note".to_string(),
            ),
            (
                "note:vlt:local:0123456789ab:abcdef012345:extra".to_string(),
                "note".to_string(),
            ),
            (
                "note:vlt::0123456789ab:abcdef012345".to_string(),
                "note".to_string(),
            ),
            (
                "sym:repo:local:0123456789ab:abcdef012345:123456789abc".to_string(),
                "Symbol/Function".to_string(),
            ),
            (
                "sym:repo:local:0123456789ab:abcdef012345:123456789abc:7:extra".to_string(),
                "Symbol/Function".to_string(),
            ),
            // Invalid instance and noncanonical hashes.
            (
                "note:vlt:local box:0123456789ab:abcdef012345".to_string(),
                "note".to_string(),
            ),
            (
                "note:vlt:local:0123456789AB:abcdef012345".to_string(),
                "note".to_string(),
            ),
            (
                "tag:vlt:local:0123456789ab:abcdef01234g".to_string(),
                "note".to_string(),
            ),
            (
                "sym:repo:local:0123456789ab:abcdef01234:123456789abc:7".to_string(),
                "Symbol/Function".to_string(),
            ),
            // Bad, overflowing, and empty symbol lines.
            (
                "sym:repo:local:0123456789ab:abcdef012345:123456789abc:not-a-line".to_string(),
                "Symbol/Function".to_string(),
            ),
            (
                "sym:repo:local:0123456789ab:abcdef012345:123456789abc:4294967296".to_string(),
                "Symbol/Function".to_string(),
            ),
            (
                "sym:repo:local:0123456789ab:abcdef012345:123456789abc:".to_string(),
                "Symbol/Function".to_string(),
            ),
            // A canonical UID must agree with the row's presentation domain.
            (valid_note, "Symbol/Function".to_string()),
            (valid_symbol, "note".to_string()),
        ] {
            let local = complete_search_response(
                "needle",
                vec![json!({"uid": uid, "kind": kind, "title": "needle"})],
            );
            let merged =
                merge_json_results(&local, &complete_search_response("needle", Vec::new()));
            assert_eq!(
                merged["total_matches_relation"], "gte",
                "invalid UID must remain unkeyed and cannot prove exactness: {local}"
            );
        }
    }

    #[test]
    fn merge_json_results_invalid_uids_do_not_inflate_the_proven_lower_bound() {
        let local = complete_search_response(
            "needle",
            vec![json!({
                "uid": "note:vlt:local:0123456789ab",
                "kind": "note",
                "title": "local"
            })],
        );
        let server = complete_search_response(
            "needle",
            vec![json!({
                "uid": "note:vlt:server:fedcba987654",
                "kind": "note",
                "title": "server"
            })],
        );

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["returned_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(
            merged["total_matches"], 1,
            "invalid presentation IDs cannot prove two distinct logical entities"
        );
    }

    #[test]
    fn merge_json_results_leading_zero_symbol_line_cannot_prove_or_inflate_union() {
        let canonical_uid = symbol_search_uid(
            "local",
            "https://github.com/acme/repo",
            "src/lib.rs",
            "needle",
            42,
        );
        let server_canonical_uid = symbol_search_uid(
            "server",
            "https://github.com/acme/repo",
            "src/lib.rs",
            "needle",
            42,
        );
        let malformed_uid = format!(
            "{}:042",
            server_canonical_uid
                .strip_suffix(":42")
                .expect("constructor must use canonical decimal line spelling")
        );
        let local = complete_search_response(
            "needle",
            vec![json!({
                "uid": canonical_uid,
                "kind": "Symbol/Function",
                "title": "canonical"
            })],
        );
        let server = complete_search_response(
            "needle",
            vec![json!({
                "uid": malformed_uid,
                "kind": "Symbol/Function",
                "title": "malformed"
            })],
        );

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["returned_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(
            merged["total_matches"], 1,
            "malformed line spelling cannot prove a second identity or inflate the lower bound"
        );
    }

    #[test]
    fn merge_json_results_discards_contradictory_equal_count_exact_metadata() {
        let duplicate = note_search_row("local", "/shared/vault", "notes/needle.md", "needle");
        let contradictory = json!({
            "query": "needle",
            "engine": "bm25",
            "total_matches": 2,
            "total_matches_relation": "eq",
            "returned_matches": 2,
            "truncated": true,
            "results": [duplicate.clone(), duplicate],
            "expansion_terms": [],
        });

        let merged = merge_json_results(
            &contradictory,
            &complete_search_response("needle", Vec::new()),
        );

        assert_eq!(merged["returned_matches"], 1);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(
            merged["total_matches"], 1,
            "contradictory source total must not outrank the one proven identity"
        );
    }

    #[test]
    fn merge_json_results_uses_uid_identity_for_concise_notes_and_tags() {
        let local = complete_search_response(
            "needle",
            vec![
                note_search_row(
                    "local-instance",
                    "/shared/vault",
                    "notes/needle.md",
                    "needle",
                ),
                tag_search_row("local-instance", "/shared/vault", "needle"),
            ],
        );
        let server = complete_search_response(
            "needle",
            vec![
                note_search_row(
                    "server-instance",
                    "/shared/vault",
                    "notes/needle.md",
                    "needle",
                ),
                tag_search_row("server-instance", "/shared/vault", "needle"),
            ],
        );

        let mappings = VaultMappings::from([(
            nestweaver_schema::uid::vault_uid("local-instance", "/shared/vault"),
            nestweaver_schema::uid::vault_uid("server-instance", "/shared/vault"),
        )]);
        let merged = merge_json_results_with_vault_mappings(&local, &server, &mappings);

        assert_eq!(merged["results"].as_array().unwrap().len(), 2);
        assert_eq!(merged["total_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "eq");
    }

    #[test]
    fn merge_json_results_keeps_same_path_symbols_from_distinct_repos() {
        let local = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "local",
                "https://github.com/acme/one",
                "src/lib.rs",
                "same",
                7,
            )],
        );
        let server = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "server",
                "https://github.com/acme/two",
                "src/lib.rs",
                "same",
                7,
            )],
        );

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 2);
        assert_eq!(merged["total_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "eq");
    }

    #[test]
    fn merge_json_results_deduplicates_detailed_substring_notes_without_locations() {
        let mut local_note = note_search_row("local", "/shared/vault", "notes/needle.md", "needle");
        local_note["score"] = json!(1.0);
        local_note["matched_headings"] = json!(["needle heading"]);
        let mut server_note =
            note_search_row("server", "/shared/vault", "notes/needle.md", "needle");
        server_note["score"] = json!(1.0);
        server_note["matched_headings"] = json!(["needle heading"]);
        let local = complete_search_response("needle", vec![local_note]);
        let server = complete_search_response("needle", vec![server_note]);

        let mappings = VaultMappings::from([(
            nestweaver_schema::uid::vault_uid("local", "/shared/vault"),
            nestweaver_schema::uid::vault_uid("server", "/shared/vault"),
        )]);
        let merged = merge_json_results_with_vault_mappings(&local, &server, &mappings);

        assert_eq!(merged["results"].as_array().unwrap().len(), 1);
        assert_eq!(merged["total_matches"], 1);
        assert_eq!(merged["total_matches_relation"], "eq");
    }

    #[test]
    fn merge_json_results_keeps_same_title_note_and_symbol_distinct() {
        let local = complete_search_response(
            "needle",
            vec![note_search_row(
                "local",
                "/shared/vault",
                "notes/needle.md",
                "needle",
            )],
        );
        let server = complete_search_response(
            "needle",
            vec![symbol_search_row(
                "server",
                "https://github.com/acme/server",
                "src/lib.rs",
                "needle",
                7,
            )],
        );

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 2);
        assert_eq!(merged["total_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "eq");
    }

    #[test]
    fn merge_json_results_unkeyed_rows_never_prove_or_inflate_a_union() {
        let unkeyed = json!({"kind": "note", "title": "needle"});
        let local = complete_search_response("needle", vec![unkeyed.clone()]);
        let server = complete_search_response("needle", vec![unkeyed]);

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 2);
        assert_eq!(merged["returned_matches"], 2);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(
            merged["total_matches"], 1,
            "unkeyed presentation rows cannot prove distinct logical entities"
        );
    }

    #[test]
    fn merge_json_results_duplicate_uid_inside_a_source_cannot_prove_exactness() {
        let duplicate = note_search_row(
            "local-instance",
            "/shared/vault",
            "notes/needle.md",
            "needle",
        );
        let local = complete_search_response("needle", vec![duplicate.clone(), duplicate]);
        let server = complete_search_response("needle", Vec::new());

        let merged = merge_json_results(&local, &server);

        assert_eq!(merged["results"].as_array().unwrap().len(), 1);
        assert_eq!(merged["total_matches_relation"], "gte");
        assert_eq!(merged["truncated"], true);
    }

    #[test]
    fn wrap_merged_response_has_metadata() {
        let results = vec![json!({"name": "a"})];
        let wrapped = wrap_merged_response(results, &["local", "server"]);
        assert!(wrapped["results"].is_array());
        // _meta provenance
        assert!(wrapped["_meta"].is_object());
        let meta = &wrapped["_meta"];
        assert_eq!(meta["scope"], "hybrid");
        let sources = meta["sources"].as_array().unwrap();
        assert!(sources.len() >= 2);
    }

    #[test]
    fn wrap_merged_response_single_source_scope() {
        let results = vec![json!({"name": "a"})];
        let wrapped = wrap_merged_response(results, &["local"]);
        assert_eq!(wrapped["_meta"]["scope"], "local");
    }

    #[test]
    fn inject_or_wrap_provenance_wraps_bare_array() {
        let mut val = json!([{"name": "server_only"}]);
        inject_or_wrap_provenance(&mut val, &["server"], &[]);

        assert_eq!(val["results"][0]["name"], "server_only");
        assert_eq!(val["_meta"]["sources"][0], "server");
        assert_eq!(val["_meta"]["scope"], "server");
    }

    #[test]
    fn inject_provenance_adds_meta() {
        let mut val = json!({"results": [1, 2, 3]});
        inject_or_wrap_provenance(&mut val, &["local", "acme"], &["repo-a".to_string()]);
        assert!(val["_meta"].is_object());
        assert_eq!(val["_meta"]["scope"], "hybrid");
        assert_eq!(val["_meta"]["stale_repos"][0], "repo-a");
        assert_eq!(val["_meta"]["sources"][0], "local");
        assert_eq!(val["_meta"]["sources"][1], "acme");
    }

    #[test]
    fn inject_provenance_local_only_scope() {
        let mut val = json!({"results": []});
        inject_or_wrap_provenance(&mut val, &["local"], &[]);
        assert_eq!(val["_meta"]["scope"], "local");
        assert!(val["_meta"]["stale_repos"].as_array().unwrap().is_empty());
    }

    #[test]
    fn merge_structured_response_preserves_schema() {
        let local = json!({
            "seeds": [{"uid": "s1", "label": "foo"}],
            "connected": [
                {"uid": "c1", "label": "bar", "score": 0.9},
                {"uid": "c2", "label": "baz", "score": 0.7}
            ],
            "unresolved_seeds": []
        });
        let server = json!({
            "seeds": [{"uid": "s2", "label": "qux"}],
            "connected": [
                {"uid": "c3", "label": "quux", "score": 0.8},
                {"uid": "c1", "label": "bar", "score": 0.85}
            ],
            "unresolved_seeds": []
        });

        let merged = merge_structured_results(&local, &server);

        assert!(
            merged.get("connected").is_some(),
            "connected field must be preserved"
        );
        assert!(
            merged.get("seeds").is_some(),
            "seeds field must be preserved"
        );
        assert!(merged.get("_meta").is_some(), "_meta must be present");
        let connected = merged["connected"].as_array().unwrap();
        assert!(
            connected.len() >= 3,
            "should merge connected items from both"
        );
    }

    #[test]
    fn merge_flat_response_uses_results_envelope() {
        let local = json!({"results": [{"uid": "r1", "score": 0.9}]});
        let server = json!({"results": [{"uid": "r2", "score": 0.8}]});

        let merged = merge_structured_results(&local, &server);
        assert!(merged.get("results").is_some());
    }

    #[test]
    fn merge_structured_preserves_project_metadata() {
        let local = json!({
            "project": "billing",
            "project_uid": "uid-123",
            "seeds_expanded": 5,
            "tokens_used": 1200,
            "token_budget": 5000,
            "external_refs": [{"url": "https://example.com"}],
            "seeds": [{"uid": "s1"}],
            "connected": [{"uid": "c1", "score": 0.9}],
        });
        let server = json!({
            "project": "billing",
            "project_uid": "uid-456",
            "seeds": [],
            "connected": [{"uid": "c2", "score": 0.8}],
        });

        let merged = merge_structured_results(&local, &server);

        assert_eq!(merged["project"], "billing");
        assert_eq!(merged["project_uid"], "uid-123");
        assert_eq!(merged["seeds_expanded"], 5);
        assert_eq!(merged["tokens_used"], 1200);
        assert_eq!(merged["token_budget"], 5000);
        assert!(merged.get("external_refs").is_some());
    }

    /// Shape of a `brain_search` response as both tiers emit it today:
    /// keyword/BM25-only, so `semantic_applied: false` and no degradation.
    fn brain_search_tier(uid: &str, semantic_applied: bool, degraded: &[&str]) -> Value {
        json!({
            "query": "fn",
            "engine": "bm25",
            "results": [{"uid": uid, "score": 0.9}],
            "total_matches": 1,
            "total_matches_relation": "eq",
            "returned_matches": 1,
            "truncated": false,
            "semantic_applied": semantic_applied,
            "degraded_components": degraded,
        })
    }

    #[test]
    fn merge_carries_honesty_fields_when_both_tiers_are_keyword_only() {
        // The live case: both tiers are BM25-only. The merged response must
        // still SAY so — dropping the fields is the ambiguity they exist to
        // remove.
        let merged = merge_json_results(
            &brain_search_tier("a", false, &[]),
            &brain_search_tier("b", false, &[]),
        );
        assert_eq!(merged["semantic_applied"], json!(false));
        assert_eq!(merged["degraded_components"], json!([]));
    }

    #[test]
    fn merge_semantic_applied_is_conjunctive_across_tiers() {
        // One tier with a semantic leg and one without produces a merged row
        // set that is only partly semantically ranked; claiming `true` would
        // overclaim on the lexical half.
        let mixed = merge_json_results(
            &brain_search_tier("a", true, &[]),
            &brain_search_tier("b", false, &[]),
        );
        assert_eq!(mixed["semantic_applied"], json!(false));

        let mixed_other_way = merge_json_results(
            &brain_search_tier("a", false, &[]),
            &brain_search_tier("b", true, &[]),
        );
        assert_eq!(mixed_other_way["semantic_applied"], json!(false));

        // Only when EVERY contributing tier applied it is it true of the whole.
        let both = merge_json_results(
            &brain_search_tier("a", true, &[]),
            &brain_search_tier("b", true, &[]),
        );
        assert_eq!(both["semantic_applied"], json!(true));
    }

    #[test]
    fn merge_degraded_components_unions_and_dedupes() {
        // A component degraded in either tier is degraded in the merged answer.
        let merged = merge_json_results(
            &brain_search_tier("a", false, &["semantic", "reranker"]),
            &brain_search_tier("b", false, &["semantic", "expansion"]),
        );
        assert_eq!(
            merged["degraded_components"],
            json!(["semantic", "reranker", "expansion"]),
            "union in local-then-server encounter order, deduplicated"
        );
    }

    #[test]
    fn merge_preserves_structured_semantic_unavailability() {
        let local = brain_search_tier("a", false, &[]);
        let mut server = brain_search_tier("b", false, &["semantic"]);
        server["semantic_unavailable"] = json!({
            "cause": "embedding_identity",
            "reason": "embedding_identity_unreadable",
            "error": "malformed persisted metadata",
            "remediation": "repair the identity",
        });

        let merged = merge_json_results(&local, &server);
        assert_eq!(
            merged["semantic_unavailable"]["reason"],
            "embedding_identity_unreadable"
        );
        assert_eq!(
            merged["semantic_unavailable"]["error"],
            "malformed persisted metadata"
        );
    }

    #[test]
    fn merge_cannot_claim_semantic_for_a_tier_that_did_not_report_it() {
        // Defensive only: not reachable for brain_search today, since both tiers
        // go through `dispatch_typed_brain_search` (which always emits both keys)
        // and proto3 scalars decode an older server to `false`/`[]` rather than
        // to an absent field. If a partial response ever does arrive, the merge
        // must not upgrade it to a claim — and must NOT invent a vocabulary term
        // in `degraded_components`, whose documented values are consumed by
        // agents as "retrieval fell back to lexical ranking".
        let mut partial = brain_search_tier("b", false, &[]);
        partial.as_object_mut().unwrap().remove("semantic_applied");

        let merged = merge_json_results(&brain_search_tier("a", true, &[]), &partial);
        assert_eq!(
            merged["semantic_applied"],
            json!(false),
            "a tier that did not report cannot be assumed to have applied it"
        );
        assert_eq!(
            merged["degraded_components"],
            json!([]),
            "an unreported field is not a degraded component; do not manufacture one"
        );
    }

    #[test]
    fn merge_omits_honesty_fields_when_no_tier_reported_them() {
        // Two tiers that both predate the fields (or a tool that never had
        // them). Synthesizing `false` here would manufacture a claim nobody
        // made and destroy the "not implemented / older server" signal that an
        // absent field carries.
        let local = json!({"results": [{"uid": "a", "score": 0.9}]});
        let server = json!({"results": [{"uid": "b", "score": 0.8}]});
        let merged = merge_json_results(&local, &server);
        assert!(merged.get("semantic_applied").is_none());
        assert!(merged.get("degraded_components").is_none());
    }

    /// Shape of a `brain_context` / `project_context` response: the structured
    /// `connected` envelope, which `merge_structured_results` rebuilds field by
    /// field. Unlike `brain_search` these tools have a real semantic leg, so
    /// `semantic_applied` can genuinely be `true` on either tier.
    fn brain_context_tier(uid: &str, semantic_applied: bool, degraded: &[&str]) -> Value {
        json!({
            "seeds": [{"uid": format!("seed-{uid}"), "title": "seed"}],
            "connected": [{"uid": uid, "title": uid, "score": 0.9}],
            "seeds_expanded": 1,
            "tokens_used": 100,
            "token_budget": 4000,
            "semantic_applied": semantic_applied,
            "degraded_components": degraded,
        })
    }

    #[test]
    fn merge_structured_carries_honesty_fields() {
        // The `connected`-schema path (brain_context / project_context) rebuilds
        // its envelope key by key, so these have to be re-added deliberately —
        // and they matter MORE here than on brain_search, because these tools
        // actually have a semantic leg.
        let merged = merge_structured_results(
            &brain_context_tier("a", true, &[]),
            &brain_context_tier("b", true, &[]),
        );
        assert_eq!(merged["connected"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            merged["semantic_applied"],
            json!(true),
            "both tiers applied a semantic leg, so the merged answer did"
        );
        assert_eq!(merged["degraded_components"], json!([]));
    }

    #[test]
    fn merge_structured_semantic_applied_is_conjunctive() {
        // Reachable in production on this path: two daemons need not agree on
        // whether an embedding model is loaded. The merged `connected` array
        // then contains purely lexical rows, so `true` would overclaim.
        for (local_semantic, server_semantic) in [(true, false), (false, true)] {
            let merged = merge_structured_results(
                &brain_context_tier("a", local_semantic, &[]),
                &brain_context_tier("b", server_semantic, &[]),
            );
            assert_eq!(
                merged["semantic_applied"],
                json!(false),
                "a mixed merge ({local_semantic}/{server_semantic}) must not claim semantic ranking"
            );
            // The mixed case is a loss of resolution, NOT a degradation: a tier
            // that never requested a semantic leg did not fall back from one.
            // Manufacturing a marker here would put a value into a vocabulary
            // whose only documented member is "semantic".
            assert_eq!(
                merged["degraded_components"],
                json!([]),
                "a mixed merge must not invent a degradation marker"
            );
        }
    }

    #[test]
    fn merge_structured_degraded_components_unions_and_dedupes() {
        // "semantic" is the only value in the documented vocabulary, and it is
        // genuinely reachable here: a tier that requested a semantic leg and
        // could not run it reports it, and that degradation must remain visible
        // in the merged answer even if the other tier was healthy.
        let merged = merge_structured_results(
            &brain_context_tier("a", false, &["semantic"]),
            &brain_context_tier("b", false, &["semantic"]),
        );
        assert_eq!(
            merged["degraded_components"],
            json!(["semantic"]),
            "deduplicated union, not a concatenation"
        );

        let one_sided = merge_structured_results(
            &brain_context_tier("a", true, &[]),
            &brain_context_tier("b", false, &["semantic"]),
        );
        assert_eq!(
            one_sided["degraded_components"],
            json!(["semantic"]),
            "a server-side degradation must not be hidden behind a healthy local tier"
        );
        assert_eq!(one_sided["semantic_applied"], json!(false));

        // Distinct per-tier values, so the assertion can actually tell a union
        // apart from "whatever the local tier said". A single-element expected
        // value cannot: it passes identically whether one tier or both reported.
        //
        // NOT VOCABULARY. `"reranker"` and `"expansion"` are deliberately
        // chosen because nothing in this codebase emits them: the merge is a
        // value-agnostic string union, and inputs no producer can generate are
        // what prove that, where reusing `"semantic"` twice would not. The
        // real, complete vocabulary is exactly one value, `"semantic"`, as
        // stated in `agent_guide`, README.md and docs/server-mode.md — if you
        // arrived here by grepping `degraded_components` for what values exist,
        // these two are not among them. (Same convention as the `brain_search`
        // sibling test `merge_degraded_components_unions_and_dedupes`, which
        // has used these names since before the structured merge carried these
        // fields; keeping them aligned beats two conventions in one file.)
        let distinct = merge_structured_results(
            &brain_context_tier("a", false, &["semantic"]),
            &brain_context_tier("b", false, &["reranker"]),
        );
        assert_eq!(
            distinct["degraded_components"],
            json!(["semantic", "reranker"]),
            "union of distinct per-tier values, in local-then-server order"
        );

        // Overlap plus a distinct value: dedup and order together.
        let overlapping = merge_structured_results(
            &brain_context_tier("a", false, &["semantic", "reranker"]),
            &brain_context_tier("b", false, &["reranker", "expansion"]),
        );
        assert_eq!(
            overlapping["degraded_components"],
            json!(["semantic", "reranker", "expansion"]),
            "deduplicated, first-seen order preserved across tiers"
        );
    }

    #[test]
    fn merge_structured_omits_honesty_fields_when_no_tier_reported_them() {
        // An older server (or a response predating the fields) must not be
        // upgraded into a manufactured `false`: on a merged response, absence
        // has to keep meaning "no tier reported".
        let mut local = brain_context_tier("a", false, &[]);
        let mut server = brain_context_tier("b", false, &[]);
        for tier in [&mut local, &mut server] {
            let obj = tier.as_object_mut().unwrap();
            obj.remove("semantic_applied");
            obj.remove("degraded_components");
        }
        let merged = merge_structured_results(&local, &server);
        assert!(
            merged.get("connected").is_some(),
            "still a structured merge"
        );
        assert!(merged.get("semantic_applied").is_none());
        assert!(merged.get("degraded_components").is_none());
    }
}

/// Apply the caller's cap after cross-tier ranking/deduplication, per public kind:
/// notes and tags together, symbols apart (nw-999).
pub fn cap_brain_search_results(value: &mut Value, limit: usize) {
    let Some(rows) = value.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    let before = rows.len();
    let mut counts = HashMap::<String, usize>::new();
    rows.retain(|row| {
        let kind = row.get("kind").and_then(Value::as_str).unwrap_or("unknown");
        // The cap key is a case-folded logical kind (nw-940); the row's own
        // `kind` label is never rewritten. `Symbol/*` folds first.
        // nw-999: tags share the note bucket, as in the local search (notes
        // and tags together, symbols apart), so a federated search stays
        // within the documented 2x `limit`.
        let key = if kind.starts_with("Symbol/") {
            "symbol".to_string()
        } else {
            match kind.to_ascii_lowercase().as_str() {
                "tag" => "note".to_string(),
                folded => folded.to_string(),
            }
        };
        let count = counts.entry(key).or_default();
        *count += 1;
        *count <= limit
    });
    let returned = rows.len();
    value["returned_matches"] = serde_json::json!(returned);
    value["limit_per_kind"] = serde_json::json!(limit);
    if returned < before {
        value["truncated"] = Value::Bool(true);
    }
}

#[cfg(test)]
mod hardening_cap_tests {
    use super::*;
    #[test]
    fn caps_symbol_subtypes_together_and_keeps_counts_and_degradation() {
        let tier = |prefix: &str| {
            serde_json::json!({
            "query":"x", "results":[
                {"uid":format!("{prefix}a"),"kind":"Symbol/Function"},
                {"uid":format!("{prefix}b"),"kind":"Symbol/Class"},
                {"uid":format!("{prefix}c"),"kind":"note"}],
            "total_matches":3,"returned_matches":3,"total_matches_relation":"eq","truncated":false,
            "engine_warning":"lexical fallback"})
        };
        let mut value = merge_json_results(&tier("a"), &tier("b"));
        cap_brain_search_results(&mut value, 1);
        assert_eq!(value["results"].as_array().unwrap().len(), 2);
        assert_eq!(value["returned_matches"], 2);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["engine_warnings"].as_array().unwrap().len(), 2);
        assert!(value["total_matches"].as_u64().unwrap() >= 2);
    }

    fn cap_rows(kinds: &[(&str, &str)], limit: usize) -> Value {
        let results: Vec<Value> = kinds
            .iter()
            .map(|(uid, kind)| serde_json::json!({"uid": uid, "kind": kind}))
            .collect();
        let mut value = serde_json::json!({"results": results, "truncated": false});
        cap_brain_search_results(&mut value, limit);
        value
    }

    fn kept(value: &Value) -> Vec<(String, String)> {
        value["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["uid"].as_str().unwrap().to_string(),
                    r["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn caps_differently_cased_kinds_together_and_preserves_labels() {
        let value = cap_rows(
            &[
                ("a", "Note"),
                ("b", "note"),
                ("c", "Tag"),
                ("d", "tag"),
                ("e", "Symbol/Function"),
                ("f", "Symbol/Class"),
            ],
            1,
        );
        assert_eq!(
            kept(&value),
            vec![
                ("a".to_string(), "Note".to_string()),
                ("e".to_string(), "Symbol/Function".to_string()),
            ]
        );
        assert_eq!(value["truncated"], true);
        assert_eq!(value["returned_matches"], 2);
        assert_eq!(value["limit_per_kind"], 1);
    }

    #[test]
    fn symbol_subtypes_share_a_cap_with_a_bare_symbol_kind() {
        let value = cap_rows(&[("a", "Symbol/Function"), ("b", "symbol")], 1);
        assert_eq!(kept(&value).len(), 1);
        assert_eq!(value["truncated"], true);
    }

    #[test]
    fn cap_controls_limit_two_and_distinct_kinds() {
        let value = cap_rows(&[("a", "Note"), ("b", "note"), ("c", "note")], 2);
        assert_eq!(kept(&value).len(), 2);
        assert_eq!(value["truncated"], true);
        // nw-999: notes and tags share one cap, as in the local search; symbols
        // keep their own.
        let value = cap_rows(&[("a", "note"), ("b", "tag")], 1);
        assert_eq!(kept(&value).len(), 1);
        assert_eq!(value["truncated"], true);
        let value = cap_rows(&[("a", "note"), ("c", "symbol")], 1);
        assert_eq!(kept(&value).len(), 2);
        assert_eq!(value["truncated"], false);
    }

    #[test]
    fn a_note_a_tag_and_a_symbol_at_limit_one_keep_one_note_or_tag_and_the_symbol() {
        let value = cap_rows(&[("a", "note"), ("b", "tag"), ("c", "Symbol/Function")], 1);
        assert_eq!(
            kept(&value),
            vec![
                ("a".to_string(), "note".to_string()),
                ("c".to_string(), "Symbol/Function".to_string()),
            ]
        );
    }
}

/// A request override wins; otherwise respect the stricter resolved tier configuration.
pub fn brain_search_limit(params: &Value, local: &Value, server: &Value) -> usize {
    params
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .or_else(|| {
            [local, server]
                .into_iter()
                .filter_map(|v| {
                    v.get("limit_per_kind")
                        .and_then(Value::as_u64)
                        .filter(|n| *n > 0)
                })
                .min()
        })
        .unwrap_or(20) as usize
}
