//! Two-tier impact composition — combine an already-computed LOCAL impact
//! result with an upstream server's org-wide impact into a
//! `{ local_impact, org_wide_impact }` response.
//!
//! The LOCAL tier is parameterized: callers run the tool against their local
//! daemon themselves and pass the resulting JSON in. This crate only handles
//! the upstream query, instance-independent repo dedup, and response
//! assembly — no `DaemonClient` coupling.

use std::sync::Mutex;
use std::time::Instant;

use serde_json::Value;
use tracing::debug;

use crate::dispatch::dispatch_json_rpc_authed_profile;
use crate::health::{
    effective_timeout_for_tool, eject_with_cap, handle_query_timeout_for_tool, is_upstream_down,
    log_tool_timeout,
};
use crate::results::inject_or_wrap_provenance;
use crate::upstream::UpstreamHandle;

/// Execute the org-wide half of a two-tier impact query and combine it with
/// the already-computed local result.
///
/// When an upstream server is available:
/// 1. Take the LOCAL result (computed by the caller against its local tier)
/// 2. Query the server for the same tool
/// 3. Combine into a response with `local_impact` and `org_wide_impact` sections
///
/// Used for blast_radius, brain_impact, and affected_tests.
pub async fn two_tier_query(
    local_result: Value,
    upstreams: &[UpstreamHandle],
    ejection_guard: &Mutex<()>,
    tool_name: &str,
    params: &Value,
) -> Value {
    two_tier_query_profile(
        local_result,
        upstreams,
        ejection_guard,
        tool_name,
        params,
        nestweaver_schema::ToolDeliveryProfile::FullCli,
    )
    .await
}

pub async fn two_tier_query_profile(
    local_result: Value,
    upstreams: &[UpstreamHandle],
    ejection_guard: &Mutex<()>,
    tool_name: &str,
    params: &Value,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Value {
    two_tier_query_profile_preferred(
        local_result,
        upstreams,
        ejection_guard,
        tool_name,
        params,
        profile,
        None,
    )
    .await
}

/// Preserve entity ownership when the caller resolved a target on a specific
/// configured peer. An unavailable owner must never fall through to another
/// peer's clean miss. All peers still participate in health/ejection budgeting.
pub async fn two_tier_query_profile_preferred(
    mut local_result: Value,
    upstreams: &[UpstreamHandle],
    ejection_guard: &Mutex<()>,
    tool_name: &str,
    params: &Value,
    profile: nestweaver_schema::ToolDeliveryProfile,
    preferred: Option<&str>,
) -> Value {
    if let Some(name) = preferred
        && !upstreams
            .iter()
            .any(|upstream| upstream.name == name && upstream.is_healthy())
    {
        let mut response = assemble_two_tier(local_result, None, name);
        inject_or_wrap_provenance(&mut response, &["local"], &[]);
        return response;
    }
    // 1. If no healthy upstream is configured, return local-only with clear
    // annotation.
    if !upstreams.iter().any(|u| u.is_healthy()) {
        inject_or_wrap_provenance(&mut local_result, &["local"], &[]);
        if let Some(obj) = local_result.as_object_mut() {
            obj.insert("tier".to_string(), Value::String("local_only".into()));
        }
        return local_result;
    }

    // 2. Query upstream for org-wide impact.
    let upstream = match upstreams
        .iter()
        .find(|u| u.is_healthy() && preferred.is_none_or(|name| u.name == name))
    {
        Some(u) => u,
        None => {
            inject_or_wrap_provenance(&mut local_result, &["local"], &[]);
            if let Some(obj) = local_result.as_object_mut() {
                obj.insert("tier".to_string(), Value::String("local_only".into()));
                obj.insert(
                    "org_note".to_string(),
                    Value::String("upstream unavailable — showing local impact only".into()),
                );
            }
            return local_result;
        }
    };

    if let Err(error) = upstream.ensure_connected().await {
        upstream.record_query_outcome(crate::upstream::QueryOutcome::Unavailable);
        if is_upstream_down(&error) {
            eject_with_cap(
                upstream,
                upstreams,
                ejection_guard,
                "two-tier cold connect failed",
            );
        }
        let mut result = assemble_two_tier(local_result, None, &upstream.name);
        inject_or_wrap_provenance(&mut result, &["local"], &[]);
        return result;
    }

    let server_name = upstream.name.clone();
    let mut up_client = upstream.client();
    let token = upstream.auth_token().map(|t| t.to_string());
    // Route the org-wide tier through the adaptive resolver instead of the
    // static configured timeout, mirroring query_upstream/query_merge.
    let timeout = effective_timeout_for_tool(upstream.mode, upstream, tool_name);
    let tool = tool_name.to_string();

    let server_params = params.clone();
    let started = Instant::now();
    let server_result = match tokio::time::timeout(
        timeout,
        dispatch_json_rpc_authed_profile(
            &mut up_client,
            &tool,
            &server_params,
            token.as_deref(),
            profile,
        ),
    )
    .await
    {
        Ok(Ok(result)) => {
            upstream.record_tool_latency(tool_name, started.elapsed());
            if crate::results::reply_usable_for(tool_name, params, &result) {
                Some(result)
            } else {
                // nw-tw8v: the upstream answered, but not with this tool's
                // answer. Treat it as a failed attempt: no org-wide tier, no
                // upstream in `_meta.sources`, and an `unusable` outcome.
                upstream.record_query_outcome(crate::upstream::QueryOutcome::Unusable);
                debug!(tool = %tool, "org-wide two-tier reply is not a usable answer");
                None
            }
        }
        Ok(Err(e)) => {
            upstream.record_query_outcome(if is_upstream_down(&e) {
                crate::upstream::QueryOutcome::Unavailable
            } else {
                crate::upstream::QueryOutcome::Rejected
            });
            debug!(error = %e, tool = %tool, "org-wide two-tier query failed");
            // Eject on a genuine outage so a dead server used only via blast_radius/impact
            // doesn't stay "healthy" and time out every call (this path bypasses query_upstream).
            if is_upstream_down(&e) {
                eject_with_cap(upstream, upstreams, ejection_guard, "two-tier query failed");
            }
            None
        }
        Err(_) => {
            upstream.record_query_outcome(crate::upstream::QueryOutcome::Timeout);
            log_tool_timeout(upstream, tool_name, timeout, started.elapsed());
            handle_query_timeout_for_tool(
                upstream.mode,
                upstream,
                upstreams,
                ejection_guard,
                tool_name,
                timeout,
                "two-tier query timed out",
            );
            None
        }
    };

    // 3. Build two-tier response.
    // The upstream is named only when it contributed a usable answer.
    let mut sources: Vec<&str> = vec!["local"];
    if server_result.is_some() {
        sources.push(server_name.as_str());
    }
    let mut response = assemble_two_tier(local_result, server_result, &server_name);
    inject_or_wrap_provenance(&mut response, &sources, &[]);

    response
}

/// Assemble the two-tier envelope from the local answer and the upstream's
/// (`None` when the upstream failed or timed out).
///
/// nw-557: when the local tier is a lookup miss (`status: "not_found"`) and
/// the org-wide tier did not find the target either (unavailable, or itself
/// `not_found`), the WHOLE call is a miss, so the local tier's not-found
/// envelope keys are lifted to the top level, where MCP's result wrapper
/// flags `isError: true`. The tiers stay nested and unchanged underneath. A
/// target the upstream found (even with zero dependents) is not a miss.
pub fn assemble_two_tier(
    local_result: Value,
    server_result: Option<Value>,
    server_name: &str,
) -> Value {
    let local_miss = is_not_found(&local_result);
    let org_miss = server_result.as_ref().is_none_or(is_not_found);
    let lifted: Vec<(String, Value)> = if local_miss && org_miss {
        [
            "status",
            "error",
            "message",
            "symbol",
            "name",
            "did_you_mean",
        ]
        .iter()
        .filter_map(|key| local_result.get(*key).map(|v| (key.to_string(), v.clone())))
        .collect()
    } else {
        Vec::new()
    };

    let mut response = serde_json::json!({
        "tier": "two_tier",
        "local_impact": local_result,
    });

    if let Some(server) = server_result {
        // Filter out results that are already in the local impact to avoid
        // duplicating repos the user has indexed locally.
        let local_repos = extract_local_repos(&response["local_impact"]);
        let filtered_server = filter_org_results(&server, &local_repos);

        response["org_wide_impact"] = serde_json::json!({
            "source_server": server_name,
            "results": filtered_server,
        });
    } else {
        response["org_wide_impact"] = serde_json::json!({
            "source_server": server_name,
            "status": "unavailable",
            "note": "upstream server query failed — showing local impact only",
        });
    }

    if let Some(object) = response.as_object_mut() {
        for (key, value) in lifted {
            object.insert(key, value);
        }
    }
    response
}

fn is_not_found(value: &Value) -> bool {
    value.get("status").and_then(Value::as_str) == Some("not_found")
}

/// Reduce a `repo_uid` to its instance-independent identity for two-tier dedup.
///
/// `repo_uid` is `repo:{instance}:{url_hash}`. The `{instance}` segment differs
/// between the LOCAL daemon (`local` / db-path hash) and the SERVER
/// (`nestweaver-server`) *by construction*, while `{url_hash}` is normalized at
/// mint time (T3.1b) and is therefore identical for the same repo across
/// instances. Matching on the full `repo_uid` never dedups across instances;
/// matching on `{url_hash}` does. This mirrors the instance-stripping the merge
/// dedup performs in [`crate::dedup::extract_identity`].
///
/// Falls back to the raw string when the value is not in canonical
/// `repo:{instance}:{url_hash}` form (e.g. a `file_path` stand-in), so both
/// sides key consistently.
pub fn repo_identity_key(repo_uid: &str) -> String {
    // "repo:{instance}:{url_hash}" -> "{url_hash}"
    repo_uid
        .strip_prefix("repo:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(_instance, url_hash)| url_hash)
        .filter(|url_hash| !url_hash.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| repo_uid.to_string())
}

/// Extract repo identifiers mentioned in local blast_radius results.
///
/// Prefers the `repo_uid` field on each symbol (populated from the graph
/// store), reduced to its instance-independent identity via
/// [`repo_identity_key`] so the local and server tiers reconcile despite their
/// differing instance segments. Falls back to `file_path` as a whole-path key
/// when `repo_uid` is absent, so the entry is still tracked — but note that
/// [`filter_org_results`] only dedups on repo identity and always KEEPS
/// org-side rows that carry no `repo_uid`, so path keys never strip org rows.
pub fn extract_local_repos(local: &Value) -> std::collections::HashSet<String> {
    let mut repos = std::collections::HashSet::new();

    for key in &["changed_symbols", "affected_symbols"] {
        if let Some(arr) = local.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(repo) = item.get("repo_uid").and_then(|v| v.as_str())
                    && !repo.is_empty()
                {
                    repos.insert(repo_identity_key(repo));
                    continue;
                }
                // Fallback: use the full file_path as identity when no
                // repo_uid is available (should not happen for indexed repos).
                if let Some(fp) = item.get("file_path").and_then(|v| v.as_str()) {
                    repos.insert(fp.to_string());
                }
            }
        }
    }

    repos
}

/// Filter org-wide results to exclude repos already covered by local impact.
///
/// Removes entries from the server's `affected_symbols` and `changed_symbols`
/// whose repo matches a repo already present in the local impact set. Repo
/// identity is compared instance-independently via [`repo_identity_key`] — the
/// full `repo_uid` carries an `{instance}` segment that differs between the
/// local daemon and the server, so a full-string match never dedups.
///
/// Rows WITHOUT a `repo_uid` are always kept: a bare `file_path` match would
/// collapse rows from DIFFERENT repos that happen to share a path (the local
/// `src/refund.js` hiding the org repo's `src/refund.js`). For impact
/// analysis a duplicate row (false positive) beats a hidden one (false
/// negative).
///
/// After filtering, the count fields (`changed_symbol_count`,
/// `affected_symbol_count`, `affected_cluster_count`, …) and the human
/// `summary` are recomputed from the post-filter rows so the response can
/// never report counts for rows that were stripped.
pub fn filter_org_results(
    server: &Value,
    local_repos: &std::collections::HashSet<String>,
) -> Value {
    if local_repos.is_empty() {
        return server.clone();
    }
    let mut filtered = server.clone();

    // Filter affected_symbols and changed_symbols arrays.
    for key in &["affected_symbols", "changed_symbols"] {
        if let Some(arr) = filtered.get_mut(key).and_then(|v| v.as_array_mut()) {
            arr.retain(|item| {
                // Dedup on repo identity only — rows without a repo_uid are
                // kept (see fn docs).
                !item
                    .get("repo_uid")
                    .and_then(|v| v.as_str())
                    .filter(|r| !r.is_empty())
                    .is_some_and(|repo| local_repos.contains(&repo_identity_key(repo)))
            });
        }
    }

    // Filter affected_clusters entries whose repo matches a local repo.
    if let Some(clusters) = filtered
        .get_mut("affected_clusters")
        .and_then(|v| v.as_array_mut())
    {
        clusters.retain(|cluster| {
            !cluster
                .get("repo_uid")
                .and_then(|v| v.as_str())
                .filter(|r| !r.is_empty())
                .is_some_and(|repo| local_repos.contains(&repo_identity_key(repo)))
        });
    }

    recompute_filtered_counts(&mut filtered);

    filtered
}

/// Recompute a filtered org-wide result's count fields and human `summary`
/// from its post-filter rows. Without this the response would echo the
/// server's pre-filter counts — e.g. `changed_symbol_count: 2` next to
/// `changed_symbols: []`, with `status: complete` / `gate_state: ok` telling
/// the consumer to trust a result whose rows are gone.
///
/// Only fields already present are rewritten (brain_impact / affected_tests
/// org results carry a different field set than blast_radius). The summary
/// mirrors the engine's `render_blast_summary` format; it is re-rendered
/// only when every input it needs is derivable from the payload.
fn recompute_filtered_counts(filtered: &mut Value) {
    let changed = filtered
        .get("changed_symbols")
        .and_then(|v| v.as_array())
        .map(|a| a.len());
    let affected = filtered
        .get("affected_symbols")
        .and_then(|v| v.as_array())
        .map(|a| a.len());
    let clusters = filtered
        .get("affected_clusters")
        .and_then(|v| v.as_array())
        .map(|a| a.len());
    // File count for the summary: distinct file_paths among the post-filter
    // changed symbols (the engine's `changed_files` list is the query input
    // and is not filtered here).
    let changed_files = filtered
        .get("changed_symbols")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("file_path").and_then(|v| v.as_str()))
                .collect::<std::collections::HashSet<_>>()
                .len()
        });

    let Some(obj) = filtered.as_object_mut() else {
        return;
    };

    if let Some(n) = changed
        && obj.contains_key("changed_symbol_count")
    {
        obj.insert("changed_symbol_count".into(), Value::from(n));
    }
    if let Some(n) = affected {
        if obj.contains_key("affected_symbol_count") {
            obj.insert("affected_symbol_count".into(), Value::from(n));
        }
        if obj.contains_key("returned_affected_symbol_count") {
            obj.insert("returned_affected_symbol_count".into(), Value::from(n));
        }
        // After dedup the returned rows ARE the org-tier view — there is no
        // hidden remainder within this filtered scope.
        if obj.contains_key("affected_symbols_truncated") {
            obj.insert("affected_symbols_truncated".into(), Value::from(false));
        }
    }
    if let Some(n) = clusters
        && obj.contains_key("affected_cluster_count")
    {
        obj.insert("affected_cluster_count".into(), Value::from(n));
    }

    // Re-render the human summary from the post-filter counts, mirroring the
    // engine's render_blast_summary format. Only when the payload carries a
    // string summary and all three row sets were filtered.
    let summary = if obj.get("summary").is_some_and(|v| v.is_string())
        && let (Some(c), Some(f), Some(a), Some(cl)) = (changed, changed_files, affected, clusters)
    {
        // JSON risk is lowercase ("low"); the engine's summary uses the
        // Debug variant name ("Low").
        let risk = obj
            .get("risk")
            .and_then(|v| v.as_str())
            .map(|r| {
                let mut chars = r.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .unwrap_or_else(|| "Unknown".to_string());
        let mut s = format!(
            "{c} changed symbol(s) in {f} file(s), \
             {a} transitively affected symbol(s), \
             {cl} cluster(s) touched. Risk: {risk}."
        );
        // Non-complete runs carry the status in the summary, matching the
        // engine's render. Status is lowercase in JSON, same as the label.
        if let Some(status) = obj.get("status").and_then(|v| v.as_str())
            && status != "complete"
        {
            s.push_str(&format!(" [status: {status}]"));
        }
        Some(s)
    } else {
        None
    };
    if let Some(s) = summary {
        obj.insert("summary".into(), Value::from(s));
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_local_repos_from_changed_symbols_with_repo_uid() {
        let local = json!({
            "changed_symbols": [
                {"uid": "1", "name": "foo", "file_path": "src/lib.rs", "repo_uid": "repo-alpha"},
                {"uid": "2", "name": "bar", "file_path": "api/handler.rs", "repo_uid": "repo-beta"},
            ],
            "affected_symbols": [
                {"uid": "3", "name": "baz", "file_path": "src/util.rs", "repo_uid": "repo-alpha"},
            ]
        });
        let repos = extract_local_repos(&local);
        assert!(repos.contains("repo-alpha"));
        assert!(repos.contains("repo-beta"));
        // Should NOT contain path components — repo_uid takes precedence.
        assert!(!repos.contains("src"));
        assert!(!repos.contains("api"));
    }

    #[test]
    fn extract_local_repos_falls_back_to_file_path() {
        // When repo_uid is absent, falls back to full file_path.
        let local = json!({
            "changed_symbols": [
                {"uid": "1", "name": "foo", "file_path": "src/lib.rs"},
            ],
            "affected_symbols": []
        });
        let repos = extract_local_repos(&local);
        assert!(repos.contains("src/lib.rs"));
    }

    /// nw-557 F1: a local miss the upstream did not find either is a miss
    /// for the whole two-tier call, so the envelope is lifted to the top.
    #[test]
    fn a_miss_on_both_tiers_lifts_the_not_found_envelope() {
        let local = json!({
            "status": "not_found", "error": "not found", "symbol": "nope",
            "message": "no symbol found: 'nope'", "did_you_mean": ["nope_fn"],
            "impact_nodes": []
        });
        for server in [
            None,
            Some(json!({"status": "not_found", "impact_nodes": []})),
        ] {
            let response = assemble_two_tier(local.clone(), server.clone(), "org");
            assert_eq!(response["status"], "not_found", "{server:?}: {response}");
            assert_eq!(response["message"], "no symbol found: 'nope'");
            assert_eq!(response["did_you_mean"], json!(["nope_fn"]));
            assert_eq!(response["local_impact"], local, "the tiers stay intact");
        }
    }

    /// Counterweight: the upstream found the target (even with no
    /// dependents), or the local tier found it: not a miss.
    #[test]
    fn a_target_found_on_either_tier_is_not_lifted() {
        let miss = json!({"status": "not_found", "error": "not found", "impact_nodes": []});
        let found = json!({"status": "ok", "impact_nodes": []});
        let org_found = assemble_two_tier(miss, Some(found.clone()), "org");
        assert!(org_found.get("status").is_none(), "{org_found}");
        let local_found = assemble_two_tier(found, None, "org");
        assert!(local_found.get("status").is_none(), "{local_found}");
    }

    #[test]
    fn filter_org_results_returns_full_for_now() {
        let server = json!({"affected_symbols": [{"name": "x"}]});
        let local_repos = std::collections::HashSet::new();
        let filtered = filter_org_results(&server, &local_repos);
        assert_eq!(filtered, server);
    }

    #[test]
    fn filter_org_results_dedups_same_repo_across_instances() {
        // Finding #6: the LOCAL tier and the SERVER's org-wide tier index the
        // SAME repo — identical normalized `url_hash` post-T3.1b — but under
        // DIFFERENT instance ids (`local` vs `nestweaver-server`). Matching on
        // the FULL `repo_uid` never coalesces, so `org_wide_impact` duplicates
        // everything the local tier already reported. Dedup must match on the
        // instance-independent repo identity and drop the redundant server rows.
        let url_hash = "abc123def456";
        let local = json!({
            "changed_symbols": [
                {"name": "process_payment", "file_path": "src/billing.rs",
                 "repo_uid": format!("repo:local:{url_hash}")},
            ],
            "affected_symbols": []
        });
        let local_repos = extract_local_repos(&local);

        let server = json!({
            "affected_symbols": [
                {"name": "process_payment", "file_path": "src/billing.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ],
            "affected_clusters": [
                {"representative_file": "src/billing.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ]
        });
        let filtered = filter_org_results(&server, &local_repos);

        let affected = filtered["affected_symbols"].as_array().unwrap();
        assert!(
            affected.is_empty(),
            "server rows for a repo already covered by the local tier must be \
             dropped despite the differing instance segment, got {affected:?}"
        );
        let clusters = filtered["affected_clusters"].as_array().unwrap();
        assert!(
            clusters.is_empty(),
            "server clusters for a locally-covered repo must be dropped too, \
             got {clusters:?}"
        );
    }

    #[test]
    fn filter_org_results_retains_distinct_repo_and_uncovered_symbol() {
        // Guard: a genuinely different repo (different `url_hash`) must NOT be
        // collapsed, and a server symbol whose repo is NOT in the local tier
        // must be RETAINED in org_wide_impact.
        let local = json!({
            "changed_symbols": [
                {"name": "f", "file_path": "src/a.rs",
                 "repo_uid": "repo:local:aaaaaaaaaaaa"},
            ],
            "affected_symbols": []
        });
        let local_repos = extract_local_repos(&local);

        let server = json!({
            "affected_symbols": [
                {"name": "g", "file_path": "src/b.rs",
                 "repo_uid": "repo:nestweaver-server:bbbbbbbbbbbb"},
            ]
        });
        let filtered = filter_org_results(&server, &local_repos);
        let affected = filtered["affected_symbols"].as_array().unwrap();
        assert_eq!(
            affected.len(),
            1,
            "a server symbol in a repo not covered locally must be retained"
        );
    }

    #[test]
    fn filter_org_results_keeps_rows_without_repo_uid_despite_matching_path() {
        // Org rows carry no `repo_uid`, and a local row
        // shares the same `file_path` in a DIFFERENT repo. Matching on the
        // bare path over-dedups — the local `src/refund.js` would hide the
        // org repo's `src/refund.js`. For impact analysis a false-positive
        // duplicate beats a false-negative hidden row, so path-only org rows
        // must be KEPT.
        let local = json!({
            "changed_symbols": [
                {"name": "process_refund", "file_path": "src/refund.js"},
            ],
            "affected_symbols": []
        });
        let local_repos = extract_local_repos(&local);
        // Local side fell back to the path key (no repo_uid available).
        assert!(local_repos.contains("src/refund.js"));

        let server = json!({
            "changed_symbols": [
                {"name": "process_refund", "file_path": "src/refund.js"},
            ],
            "affected_symbols": [
                {"name": "apply_credit", "file_path": "src/refund.js"},
            ],
            "affected_clusters": [
                {"representative_file": "src/refund.js"},
            ]
        });
        let filtered = filter_org_results(&server, &local_repos);

        assert_eq!(
            filtered["changed_symbols"].as_array().unwrap().len(),
            1,
            "path-only org changed_symbols must be kept"
        );
        assert_eq!(
            filtered["affected_symbols"].as_array().unwrap().len(),
            1,
            "path-only org affected_symbols must be kept"
        );
        assert_eq!(
            filtered["affected_clusters"].as_array().unwrap().len(),
            1,
            "path-only org clusters must be kept"
        );
    }

    #[test]
    fn filter_org_results_recomputes_counts_and_summary_after_stripping() {
        // After stripping locally-covered rows the
        // response still reported the server's pre-filter counts —
        // `changed_symbol_count: 2` next to `changed_symbols: []` with
        // `status: complete` / `gate_state: ok`. Counts and the human summary
        // must be recomputed from the post-filter rows.
        let url_hash = "abc123def456";
        let local = json!({
            "changed_symbols": [
                {"name": "process_payment", "file_path": "src/billing.rs",
                 "repo_uid": format!("repo:local:{url_hash}")},
            ],
            "affected_symbols": []
        });
        let local_repos = extract_local_repos(&local);

        let server = json!({
            "changed_files": ["src/billing.rs"],
            "risk": "low",
            "status": "complete",
            "gate_state": "ok",
            "summary": "2 changed symbol(s) in 1 file(s), 1 transitively \
                        affected symbol(s), 1 cluster(s) touched. Risk: Low.",
            "changed_symbols": [
                {"name": "process_payment", "file_path": "src/billing.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
                {"name": "process_payout", "file_path": "src/payout.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ],
            "changed_symbol_count": 2,
            "affected_symbols": [
                {"name": "charge_card", "file_path": "src/charge.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ],
            "affected_symbol_count": 1,
            "returned_affected_symbol_count": 1,
            "affected_symbols_truncated": false,
            "affected_clusters": [
                {"id": 3, "representative_file": "src/billing.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ],
            "affected_cluster_count": 1,
        });
        let filtered = filter_org_results(&server, &local_repos);

        assert!(filtered["changed_symbols"].as_array().unwrap().is_empty());
        assert!(filtered["affected_symbols"].as_array().unwrap().is_empty());
        assert!(filtered["affected_clusters"].as_array().unwrap().is_empty());
        assert_eq!(filtered["changed_symbol_count"], json!(0));
        assert_eq!(filtered["affected_symbol_count"], json!(0));
        assert_eq!(filtered["returned_affected_symbol_count"], json!(0));
        assert_eq!(filtered["affected_symbols_truncated"], json!(false));
        assert_eq!(filtered["affected_cluster_count"], json!(0));
        assert_eq!(
            filtered["summary"],
            json!(
                "0 changed symbol(s) in 0 file(s), 0 transitively affected \
                 symbol(s), 0 cluster(s) touched. Risk: Low."
            ),
            "summary must be re-rendered from the post-filter rows"
        );
        // Untouched trust fields pass through unchanged.
        assert_eq!(filtered["status"], json!("complete"));
        assert_eq!(filtered["gate_state"], json!("ok"));
    }

    #[test]
    fn filter_org_results_summary_marks_non_complete_status() {
        // A degraded server result that gets fully filtered must still carry
        // its [status: degraded] marker in the re-rendered summary.
        let url_hash = "abc123def456";
        let local = json!({
            "changed_symbols": [
                {"name": "f", "file_path": "src/a.rs",
                 "repo_uid": format!("repo:local:{url_hash}")},
            ],
            "affected_symbols": []
        });
        let local_repos = extract_local_repos(&local);

        let server = json!({
            "risk": "medium",
            "status": "degraded",
            "summary": "1 changed symbol(s) in 1 file(s), 1 transitively \
                        affected symbol(s), 0 cluster(s) touched. Risk: Medium. \
                        [status: degraded]",
            "changed_symbols": [
                {"name": "f", "file_path": "src/a.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ],
            "changed_symbol_count": 1,
            "affected_symbols": [
                {"name": "g", "file_path": "src/b.rs",
                 "repo_uid": format!("repo:nestweaver-server:{url_hash}")},
            ],
            "affected_symbol_count": 1,
            "affected_clusters": [],
            "affected_cluster_count": 0,
        });
        let filtered = filter_org_results(&server, &local_repos);
        let summary = filtered["summary"].as_str().unwrap();
        assert!(
            summary.ends_with("[status: degraded]"),
            "non-complete status must survive the re-render, got {summary:?}"
        );
        assert!(summary.contains("Risk: Medium."));
    }

    /// nw-905: one two-tier timeout is not an outage. A listener that accepts
    /// and never answers makes the adaptive deadline fire exactly once.
    #[tokio::test]
    async fn a_single_two_tier_timeout_does_not_eject_the_upstream() {
        use crate::discovery::{RoutingMode, UpstreamConfig};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = std::thread::spawn(move || {
            // Hold the connection open without speaking HTTP/2.
            let conn = listener.accept();
            std::thread::sleep(std::time::Duration::from_secs(2));
            drop(conn);
        });
        let cfg = UpstreamConfig {
            name: Some("slow".into()),
            url: format!("http://127.0.0.1:{port}"),
            token: None,
            repos: vec![],
            mode: RoutingMode::Merge,
            timeout: "200ms".into(),
            ca_cert: None,
            fallback_timeout: None,
            vault_mappings: Default::default(),
        };
        let upstreams = vec![UpstreamHandle::from_config(&cfg).unwrap()];
        let guard = Mutex::new(());
        let out = two_tier_query(
            json!({"changed_symbols": []}),
            &upstreams,
            &guard,
            "blast_radius",
            &json!({}),
        )
        .await;
        assert!(upstreams[0].is_healthy(), "one timeout must not eject");
        assert!(out.is_object());
        drop(held);
    }
    #[tokio::test]
    async fn preferred_owner_unavailable_never_queries_a_healthy_other_peer() {
        let config = |name: &str| {
            serde_json::from_value::<crate::discovery::UpstreamConfig>(
                json!({"name":name,"url":"http://127.0.0.1:1","timeout":"20ms"}),
            )
            .unwrap()
        };
        let upstreams = vec![
            UpstreamHandle::from_config(&config("A")).unwrap(),
            UpstreamHandle::from_config(&config("B")).unwrap(),
        ];
        upstreams[1].mark_unhealthy();
        let value = two_tier_query_profile_preferred(
            json!({"status":"not_found"}),
            &upstreams,
            &Mutex::new(()),
            "brain_impact",
            &json!({}),
            nestweaver_schema::ToolDeliveryProfile::FullCli,
            Some("B"),
        )
        .await;
        assert_eq!(value["org_wide_impact"]["source_server"], "B");
        assert_eq!(value["org_wide_impact"]["status"], "unavailable");
        assert_eq!(upstreams[0].query_outcome(), "skipped");
        assert!(upstreams[0].is_healthy());
    }
}
