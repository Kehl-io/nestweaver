//! JSON-RPC dispatch helpers — serialize a tool call into the daemon's
//! gRPC surface (`JsonRequest`/`JsonResponse` pass-through plus the handful
//! of typed RPCs) against ANY NestWeaver endpoint, local or upstream.

use anyhow::{Context, Result};
use serde_json::Value;
use tonic::transport::Channel;

use nestweaver_proto::nest_weaver_daemon_client::NestWeaverDaemonClient;
use nestweaver_proto::{JsonRequest, JsonResponse};

/// Dispatch a tool call to the gRPC daemon via `JsonRequest`/`JsonResponse`.
///
/// Most NestWeaver tools use the `JsonRequest { args_json }` /
/// `JsonResponse { result_json }` pass-through pattern. This function
/// serializes the params, calls the matching RPC, and deserializes the
/// response.
pub fn profiled_request<T>(
    value: T,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> tonic::Request<T> {
    let mut request = tonic::Request::new(value);
    request.metadata_mut().insert(
        nestweaver_schema::ToolDeliveryProfile::METADATA_KEY,
        tonic::metadata::MetadataValue::from_static(profile.wire_value()),
    );
    request
}

pub async fn dispatch_json_rpc(
    client: &mut NestWeaverDaemonClient<Channel>,
    tool_name: &str,
    params: &Value,
) -> Result<Value> {
    dispatch_json_rpc_authed(client, tool_name, params, None).await
}

/// Like `dispatch_json_rpc` but optionally injects a bearer token into the
/// request metadata (required for authenticated upstream servers).
pub async fn dispatch_json_rpc_authed(
    client: &mut NestWeaverDaemonClient<Channel>,
    tool_name: &str,
    params: &Value,
    auth_token: Option<&str>,
) -> Result<Value> {
    dispatch_json_rpc_authed_profile(
        client,
        tool_name,
        params,
        auth_token,
        nestweaver_schema::ToolDeliveryProfile::FullCli,
    )
    .await
}

pub async fn dispatch_json_rpc_authed_profile(
    client: &mut NestWeaverDaemonClient<Channel>,
    tool_name: &str,
    params: &Value,
    auth_token: Option<&str>,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Result<Value> {
    // ── Typed RPCs (not JsonRequest/JsonResponse) ─────────────────────
    //
    // These five tools use typed proto requests. Handle them first so
    // we don't build an unnecessary JsonRequest.
    match tool_name {
        "brain_search" => {
            return dispatch_typed_brain_search(client, params, auth_token, profile).await;
        }
        "brain_context" => {
            return dispatch_typed_brain_context(client, params, auth_token, profile).await;
        }
        "project_context" => {
            return dispatch_typed_project_context(client, params, auth_token, profile).await;
        }
        "note_get" => {
            return dispatch_typed_note_get(client, params, auth_token, profile).await;
        }
        "hub_nodes" => {
            return dispatch_typed_hub_nodes(client, params, auth_token, profile).await;
        }
        _ => {} // fall through to JsonRequest dispatch
    }

    // ── JsonRequest/JsonResponse pass-through RPCs ────────────────────
    let args_json = serde_json::to_string(params)?;
    let mut request = profiled_request(JsonRequest { args_json }, profile);

    if let Some(token) = auth_token
        && let Ok(val) = format!("Bearer {}", token).parse::<tonic::metadata::MetadataValue<_>>()
    {
        request.metadata_mut().insert("authorization", val);
    }

    let response: JsonResponse = match tool_name {
        "backlinks" | "get_backlinks" => client.get_backlinks(request).await,
        "flow_trace" => client.flow_trace(request).await,
        "blast_radius" => client.blast_radius(request).await,
        "brain_impact" | "impact" => client.impact(request).await,
        "brain_guide" => client.brain_guide(request).await,
        "brain_diff" => client.brain_diff(request).await,
        "read_symbols" => client.read_symbols(request).await,
        "regex_search" => client.regex_search(request).await,
        "count_patterns" => client.count_patterns(request).await,
        "cross_repo_contracts" => client.cross_repo_contracts(request).await,
        "contract_drift" => client.contract_drift(request).await,
        "code_context" => client.code_context(request).await,
        "dead_code" => client.dead_code(request).await,
        "brain_broken_links" => client.brain_broken_links(request).await,
        "brain_orphan_documents" => client.brain_orphan_documents(request).await,
        "brain_topic_clusters" => client.brain_topic_clusters(request).await,
        "brain_tag_graph" => client.brain_tag_graph(request).await,
        "brain_doc_stats" => client.brain_doc_stats(request).await,
        "brain_memory_lint" => client.brain_memory_lint(request).await,
        "brain_memory_consolidate" => client.brain_memory_consolidate(request).await,
        "brain_memory_related" => client.brain_memory_related(request).await,
        "detect_changes" => client.detect_changes(request).await,
        "affected_tests" => client.affected_tests(request).await,
        "clusters" => client.clusters(request).await,
        "stale_check" => client.stale_check(request).await,
        "bridge_nodes" => client.bridge_nodes(request).await,
        "get_summary" => client.get_summary(request).await,
        "investigate" => client.investigate(request).await,
        "investigate_expand" => client.investigate_expand(request).await,
        "investigate_hydrate" => client.investigate_hydrate(request).await,
        "set_extension" => client.set_extension(request).await,
        // nw-281: reuses the gated RPC nw-462 added for the CLI rather than
        // building a second write path for the same sidecar.
        "unset_extension" => client.unset_extension(request).await,
        "query_extensions" => client.query_extensions(request).await,
        "brain_status" | "brain_status_json" => client.brain_status_json(request).await,
        "export_graph" => client.export_graph(request).await,
        "search_symbols" => client.search_symbols(request).await,
        "symbol_lookup" => client.symbol_lookup(request).await,
        // Admin / listing RPCs (local-only in routing matrix, but must be
        // dispatchable so HybridClient::query can route them).
        "list_repos" => client.list_repos_json(request).await,
        "list_vaults" => client.list_vaults_json(request).await,
        "embedding_dimension" => client.embedding_dimension(request).await,
        "list_services" => client.list_services_json(request).await,
        "service_summary" => client.service_summary_json(request).await,
        "list_projects" => client.list_projects_json(request).await,
        "repo_map" => client.repo_map_json(request).await,
        "suggest_links" => client.suggest_links_json(request).await,
        "detect_implicit_projects" => client.detect_implicit_projects_json(request).await,
        "pr_impact" => client.pr_impact_json(request).await,
        _ => {
            anyhow::bail!("unsupported tool for JSON dispatch: {tool_name}");
        }
    }
    .with_context(|| format!("{tool_name} RPC failed"))?
    .into_inner();

    let parsed: Value =
        serde_json::from_str(&response.result_json).unwrap_or(Value::String(response.result_json));
    Ok(parsed)
}

/// Inject an optional bearer token into a tonic request.
fn inject_bearer_token<T>(request: &mut tonic::Request<T>, auth_token: Option<&str>) {
    if let Some(token) = auth_token
        && let Ok(val) = format!("Bearer {}", token).parse::<tonic::metadata::MetadataValue<_>>()
    {
        request.metadata_mut().insert("authorization", val);
    }
}

fn brain_search_response_to_json(
    response: &nestweaver_proto::BrainSearchResponse,
    concise: bool,
) -> Value {
    let results: Vec<Value> = response
        .results
        .iter()
        .map(|result| {
            let mut item = serde_json::json!({
                "uid": result.uid,
                "kind": result.kind,
                "title": result.title,
            });
            if !concise {
                item["score"] = Value::from(result.score);
            }
            if let Some(location) = &result.location {
                item["location"] = Value::String(location.clone());
            }
            // Parity with the local path: symbol rows carry no
            // `matched_headings` key at all — omit it when empty instead of
            // emitting a spurious `[]`.
            if !result.matched_headings.is_empty() {
                item["matched_headings"] = serde_json::json!(result.matched_headings);
            }
            if !concise && let Some(body) = &result.inline_body {
                item["inline_body"] = Value::String(body.clone());
            }
            if let Some(canonical_id) = &result.canonical_id {
                item["canonical_id"] = Value::String(canonical_id.clone());
            }
            // Parity: note rows carry their vault.
            if let Some(vault_uid) = &result.vault_uid {
                item["vault_uid"] = Value::String(vault_uid.clone());
            }
            // Parity: symbol rows name their repository.
            if let Some(repo) = &result.repo {
                item["repo"] = Value::String(repo.clone());
            }
            if let Some(repo_uid) = &result.repo_uid {
                item["repo_uid"] = Value::String(repo_uid.clone());
            }
            item
        })
        .collect();
    let returned_matches = if response.returned_matches == 0 && !results.is_empty() {
        results.len() as i32
    } else {
        response.returned_matches
    };
    let relation = if response.total_matches_relation.is_empty() {
        "gte"
    } else {
        &response.total_matches_relation
    };
    let truncated =
        response.truncated || relation != "eq" || returned_matches < response.total_matches;
    let mut value = serde_json::json!({
        "query": response.query,
        "engine": response.engine,
        "engine_warning": response.engine_warning,
        "limit_per_kind": response.limit_per_kind,
        "total_matches": response.total_matches,
        "total_matches_relation": relation,
        "returned_matches": returned_matches,
        "truncated": truncated,
        "results": results,
        "expansion_terms": response.expansion_terms,
        "semantic_applied": response.semantic_applied,
        "degraded_components": response.degraded_components,
    });
    if let Some(detail) = &response.semantic_unavailable {
        value["semantic_unavailable"] = serde_json::json!({
            "cause": detail.cause,
            "reason": detail.reason,
            "error": detail.error,
            "remediation": detail.remediation,
        });
    }
    value
}

/// Typed dispatch for `brain_search` -> `Search` RPC.
async fn dispatch_typed_brain_search(
    client: &mut NestWeaverDaemonClient<Channel>,
    params: &Value,
    auth_token: Option<&str>,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Result<Value> {
    let req = nestweaver_proto::BrainSearchRequest {
        query: params
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        limit: params.get("limit").and_then(|v| v.as_i64()).unwrap_or(20) as i32,
        response_format: params
            .get("response_format")
            .and_then(|v| v.as_str())
            .map(String::from),
        include_bodies: params
            .get("include_bodies")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        prf: params.get("prf").and_then(|v| v.as_bool()).unwrap_or(false),
        rerank: params
            .get("rerank")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        root: params
            .get("root")
            .and_then(|v| v.as_str())
            .map(String::from),
    };
    let mut request = profiled_request(req, profile);
    inject_bearer_token(&mut request, auth_token);
    let resp = client
        .search(request)
        .await
        .context("brain_search RPC failed")?
        .into_inner();
    let concise = params.get("response_format").and_then(Value::as_str) == Some("concise");
    Ok(brain_search_response_to_json(&resp, concise))
}

/// Build the typed `brain_context` request from JSON params.
///
/// Extracted for the same reason as [`project_context_request`]: the
/// argument contract can then be asserted without a live daemon. nw-430 FIX
/// 2 turned on exactly this boundary for `weight_semantic` (an explicit 0.0
/// vs. absent), and it had no test because the mapping was buried inside an
/// `async fn` that needs a gRPC channel — the same gap `project_context_request`
/// closed for nw-316.
fn brain_context_request(params: &Value) -> nestweaver_proto::BrainContextRequest {
    let seeds = params
        .get("seeds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    nestweaver_proto::BrainContextRequest {
        limit: params
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        seeds,
        token_budget: params
            .get("token_budget")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32,
        response_format: params
            .get("response_format")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        repos: json_str_array(params, "repos"),
        vaults: json_str_array(params, "vaults"),
        kinds: json_str_array(params, "kinds"),
        path_prefix: params
            .get("path_prefix")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        tags: json_str_array(params, "tags"),
        exclude_tags: json_str_array(params, "exclude_tags"),
        // nw-670 re-review F3: presence, not zero-as-unset.
        weight_ppr: params.get("weight_ppr").and_then(|v| v.as_f64()),
        weight_bm25: params.get("weight_bm25").and_then(|v| v.as_f64()),
        intent: params
            .get("intent")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        include_seeds: params
            .get("include_seeds")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        include_bodies: params
            .get("include_bodies")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        root: params
            .get("root")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        prf: params.get("prf").and_then(|v| v.as_bool()).unwrap_or(false),
        rerank: params
            .get("rerank")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        // nw-430 FIX 2: `Option`, not `.unwrap_or(0.0)`. An explicit 0.0 (what
        // `--no-embed` sends) and "never set" both used to collapse to the
        // same wire value, and the server-side `if weight_semantic > 0.0`
        // guard could not tell them apart — see the field's proto comment.
        weight_semantic: params.get("weight_semantic").and_then(|v| v.as_f64()),
        since: params
            .get("since")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        recency_weight: params
            .get("recency_weight")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        recency_half_life_days: params
            .get("recency_half_life_days")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    }
}

/// Typed dispatch for `brain_context` -> `GetContext` RPC.
/// Response is `BrainContextResponse { result_json }`.
async fn dispatch_typed_brain_context(
    client: &mut NestWeaverDaemonClient<Channel>,
    params: &Value,
    auth_token: Option<&str>,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Result<Value> {
    for key in ["weight_ppr", "weight_bm25", "weight_semantic"] {
        if params.get(key).is_some_and(|value| !value.is_number()) {
            anyhow::bail!("{key} must be a number");
        }
    }
    let req = brain_context_request(params);
    let mut request = profiled_request(req, profile);
    inject_bearer_token(&mut request, auth_token);
    let resp = client
        .get_context(request)
        .await
        .context("brain_context RPC failed")?
        .into_inner();
    let mut parsed: Value =
        serde_json::from_str(&resp.result_json).unwrap_or(Value::String(resp.result_json));
    if let Some(object) = parsed.as_object_mut() {
        object.insert(
            "semantic_applied".to_string(),
            Value::Bool(resp.semantic_applied),
        );
        object.insert(
            "degraded_components".to_string(),
            serde_json::json!(resp.degraded_components),
        );
    }
    Ok(parsed)
}

/// Build the typed `project_context` request from JSON params.
///
/// Extracted so the argument contract can be asserted without a live daemon —
/// the same idiom `src/main.rs` already uses for `bridge_nodes_rpc_args` and
/// friends. nw-316 turned on exactly this boundary, and it had no test because
/// the mapping was buried inside an `async fn` that needs a gRPC channel.
fn project_context_request(params: &Value) -> nestweaver_proto::ProjectContextRequest {
    nestweaver_proto::ProjectContextRequest {
        project: params
            .get("project")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        token_budget: params
            .get("token_budget")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32,
        kinds: json_str_array(params, "kinds"),
        // nw-316: `Option`, not `bool_or(.., true)`. Defaulting here decided
        // the value one hop before the layer that documents the default, so
        // absence could never reach the tool.
        include_components: params
            .get("include_components")
            .and_then(|value| value.as_bool()),
        intent: params
            .get("intent")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        include_seeds: params
            .get("include_seeds")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        since: params
            .get("since")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        recency_weight: params
            .get("recency_weight")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        recency_half_life_days: params
            .get("recency_half_life_days")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        response_format: params
            .get("response_format")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        repos: json_str_array(params, "repos"),
        path_prefix: params
            .get("path_prefix")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        tags: json_str_array(params, "tags"),
        exclude_tags: json_str_array(params, "exclude_tags"),
        // nw-430 FIX 1. Previously absent from this struct literal entirely
        // — the field did not exist on `ProjectContextRequest` at all, so a
        // caller's `no_embed: true` was silently dropped at exactly this
        // conversion, however carefully the JSON side of the CLI wired it.
        no_embed: params
            .get("no_embed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

/// Typed dispatch for `project_context` -> `GetProjectContext` RPC.
/// Response is `ProjectContextResponse { result_json }`.
async fn dispatch_typed_project_context(
    client: &mut NestWeaverDaemonClient<Channel>,
    params: &Value,
    auth_token: Option<&str>,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Result<Value> {
    let req = project_context_request(params);
    let mut request = profiled_request(req, profile);
    inject_bearer_token(&mut request, auth_token);
    let resp = client
        .get_project_context(request)
        .await
        .context("project_context RPC failed")?
        .into_inner();
    let parsed: Value =
        serde_json::from_str(&resp.result_json).unwrap_or(Value::String(resp.result_json));
    Ok(parsed)
}

/// Build the typed `note_get` request from JSON params. Extracted for the same
/// reason as [`project_context_request`].
fn note_get_request(params: &Value) -> nestweaver_proto::NoteGetRequest {
    nestweaver_proto::NoteGetRequest {
        uid: params.get("uid").and_then(|v| v.as_str()).map(String::from),
        title: params
            .get("title")
            .and_then(|v| v.as_str())
            .map(String::from),
        // nw-316: preserve absence; see `project_context_request`.
        include_body: params.get("include_body").and_then(|value| value.as_bool()),
        sections: json_str_array(params, "sections"),
        body_offset: params
            .get("body_offset")
            .and_then(serde_json::Value::as_u64),
        body_version: params
            .get("body_version")
            .and_then(serde_json::Value::as_str)
            .map(String::from),
    }
}

/// Typed dispatch for `note_get` -> `GetNote` RPC.
async fn dispatch_typed_note_get(
    client: &mut NestWeaverDaemonClient<Channel>,
    params: &Value,
    auth_token: Option<&str>,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Result<Value> {
    let req = note_get_request(params);
    let mut request = profiled_request(req, profile);
    inject_bearer_token(&mut request, auth_token);
    let resp = client
        .get_note(request)
        .await
        .context("note_get RPC failed")?
        .into_inner();
    nestweaver_proto::note_get_json(&resp).map_err(anyhow::Error::msg)
}

/// Typed dispatch for `hub_nodes` -> `HubNodes` RPC.
/// Response is `HubNodesResponse { result_json }`.
async fn dispatch_typed_hub_nodes(
    client: &mut NestWeaverDaemonClient<Channel>,
    params: &Value,
    auth_token: Option<&str>,
    profile: nestweaver_schema::ToolDeliveryProfile,
) -> Result<Value> {
    let req = nestweaver_proto::HubNodesRequest {
        // The MCP schema advertises 'limit'; 'top_n' kept as a backward-compat
        // alias (and it is the proto field name).
        top_n: params
            .get("limit")
            .or_else(|| params.get("top_n"))
            .and_then(|v| v.as_i64())
            .unwrap_or(10) as i32,
        response_format: params
            .get("response_format")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        // nw-468: carry the repo filter over the typed hop, or it is dropped
        // and the caller silently receives an unscoped ranking.
        repos: params
            .get("repos")
            .and_then(|v| v.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let mut request = profiled_request(req, profile);
    inject_bearer_token(&mut request, auth_token);
    let resp = client
        .hub_nodes(request)
        .await
        .context("hub_nodes RPC failed")?
        .into_inner();
    let parsed: Value =
        serde_json::from_str(&resp.result_json).unwrap_or(Value::String(resp.result_json));
    Ok(parsed)
}

/// Helper: extract a `Vec<String>` from a JSON array field.
fn json_str_array(params: &Value, key: &str) -> Vec<String> {
    params
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn typed_and_json_requests_carry_identical_delivery_metadata() {
        for profile in [
            nestweaver_schema::ToolDeliveryProfile::FullCli,
            nestweaver_schema::ToolDeliveryProfile::BoundedMcp,
        ] {
            let typed = super::profiled_request(
                super::note_get_request(&serde_json::json!({"uid":"note:test"})),
                profile,
            );
            let json = super::profiled_request(
                nestweaver_proto::JsonRequest {
                    args_json: "{}".into(),
                },
                profile,
            );
            for value in [typed.metadata(), json.metadata()] {
                assert_eq!(
                    value
                        .get(nestweaver_schema::ToolDeliveryProfile::METADATA_KEY)
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    profile.wire_value()
                );
            }
        }
    }

    use super::*;

    #[test]
    fn brain_context_count_cap_survives_typed_transport_with_token_budget() {
        let req = brain_context_request(
            &serde_json::json!({"seeds":["fixture"],"limit":2,"token_budget":1000}),
        );
        assert_eq!(req.limit, Some(2));
        assert_eq!(req.token_budget, 1000);
        assert_eq!(brain_context_request(&serde_json::json!({})).limit, None);
    }

    #[test]
    fn typed_brain_search_json_preserves_counts_and_old_response_defaults() {
        let response = nestweaver_proto::BrainSearchResponse {
            engine_warning: None,
            limit_per_kind: 0,
            query: "needle".to_string(),
            engine: "bm25".to_string(),
            total_matches: 1,
            results: vec![nestweaver_proto::SearchResultItem {
                uid: "sym:needle".to_string(),
                canonical_id: Some("canonical-needle".to_string()),
                kind: "Symbol/Function".to_string(),
                title: "needle".to_string(),
                score: 1.0,
                location: Some("src/lib.rs:1".to_string()),
                matched_headings: vec!["Needle heading".to_string()],
                inline_body: Some("detailed body".to_string()),
                vault_uid: None,
                // nw-gsd4: set both so a mapping typo between them fails.
                repo: Some("api".to_string()),
                repo_uid: Some("repo:x".to_string()),
            }],
            expansion_terms: vec!["expanded".to_string()],
            returned_matches: 0,
            total_matches_relation: String::new(),
            // Proto3 defaults from a pre-Task-7 daemon: the new scalar fields
            // decode as zero/empty/false because they were absent on the wire.
            truncated: false,
            semantic_applied: false,
            degraded_components: Vec::new(),
            semantic_unavailable: None,
        };

        let value = brain_search_response_to_json(&response, false);

        assert_eq!(value["total_matches"], 1);
        assert_eq!(value["total_matches_relation"], "gte");
        assert_eq!(value["returned_matches"], 1);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["results"][0]["canonical_id"], "canonical-needle");
        assert_eq!(value["results"][0]["repo"], "api");
        assert_eq!(value["results"][0]["repo_uid"], "repo:x");
        assert_eq!(value["expansion_terms"], serde_json::json!(["expanded"]));

        let concise = brain_search_response_to_json(&response, true);
        assert_eq!(concise["results"][0]["uid"], "sym:needle");
        assert_eq!(concise["results"][0]["canonical_id"], "canonical-needle");
        assert!(
            concise["results"][0].get("score").is_none(),
            "typed federation concise rows must stay score-free: {concise}"
        );
        assert_eq!(
            concise["results"][0]["matched_headings"],
            serde_json::json!(["Needle heading"]),
            "typed federation concise note rows must retain matched headings: {concise}"
        );
        assert!(
            concise["results"][0].get("inline_body").is_none(),
            "typed federation concise rows must omit inline bodies: {concise}"
        );

        let mut title_only_note = response;
        title_only_note.results[0].uid = "note:needle".to_string();
        title_only_note.results[0].kind = "note".to_string();
        title_only_note.results[0].canonical_id = None;
        title_only_note.results[0].matched_headings.clear();
        let concise_note = brain_search_response_to_json(&title_only_note, true);
        assert!(
            concise_note["results"][0].get("matched_headings").is_none(),
            "rows with no matched headings must omit the field (parity with the \
             daemon-proxy mapper): {concise_note}"
        );
    }

    /// nw-316. `bool_or(params, "include_components", true)` guessed the tool's
    /// default HERE, one hop before the layer that documents it, because the
    /// proto3 `bool` it fed could not carry absence. The guess was right for an
    /// absent argument and wrong in the only case that mattered: it made
    /// "unset" and "explicitly false" indistinguishable at the daemon, so a CLI
    /// flag whose clap default is `false` silently pinned the tool's documented
    /// default of `true` to false, and `project-context X` seeded PPR from a
    /// different member set than `project_context {"project":"X"}`.
    ///
    /// The field is `optional` now, so absence is representable and the
    /// assertion is on ABSENCE surviving rather than on the guess being right.
    ///
    /// WHERE ELSE? `note_get.include_body` is the same shape and is fixed with
    /// it — it is the other field the deleted helper's own doc comment named.
    #[test]
    fn absent_presence_tracked_bools_reach_the_tool_as_absent() {
        let empty = serde_json::json!({});
        let project = project_context_request(&empty);
        assert_eq!(
            project.include_components, None,
            "an absent flag must arrive absent, so the TOOL decides the default"
        );
        let note = note_get_request(&empty);
        assert_eq!(note.include_body, None);

        // Explicit values are still carried, in both directions — presence
        // tracking is what makes `false` distinguishable from silence.
        let explicit_false = serde_json::json!({ "include_components": false });
        assert_eq!(
            project_context_request(&explicit_false).include_components,
            Some(false)
        );
        let explicit_true = serde_json::json!({ "include_body": true });
        assert_eq!(note_get_request(&explicit_true).include_body, Some(true));
    }

    /// nw-430 FIX 1 (review follow-up). `no_embed` did not exist on
    /// `ProjectContextRequest` at all until this fix — the CLI put
    /// `"no_embed": true` into a JSON blob, and this exact conversion
    /// dropped the key on the floor because there was nowhere on the typed
    /// message to put it. Pinning the SEAM that broke (not a semantic-ranking
    /// observation, which a debug build without a working embedding backend
    /// cannot produce either way — see the sibling investigation): the
    /// caller's `no_embed: true` must arrive on the typed request as
    /// `no_embed == true`, and an absent/false caller value must arrive as
    /// `false`, so a future refactor of this mapping cannot silently drop it
    /// again without a red test.
    #[test]
    fn no_embed_survives_the_project_context_wire_conversion() {
        let absent = serde_json::json!({ "project": "p" });
        assert!(
            !project_context_request(&absent).no_embed,
            "an absent no_embed must arrive false, not panic or default true"
        );

        let explicit_true = serde_json::json!({ "project": "p", "no_embed": true });
        assert!(
            project_context_request(&explicit_true).no_embed,
            "no_embed: true must survive the JSON -> ProjectContextRequest conversion \
             (nw-430 FIX 1: this field did not exist on the wire at all before this fix, \
             so the caller's flag was silently dropped in transit)"
        );

        let explicit_false = serde_json::json!({ "project": "p", "no_embed": false });
        assert!(!project_context_request(&explicit_false).no_embed);
    }

    /// nw-430 FIX 2 (review follow-up). `weight_semantic` was a plain proto3
    /// `double`, so an explicit 0.0 (exactly what `--no-embed` sends via
    /// `BrainCommands::Context`'s wiring) was indistinguishable on the wire
    /// from "never set" — both decode to `0.0`, and `get_context`'s
    /// `if weight_semantic > 0.0` guard treated them identically, silently
    /// falling back to `tool_brain_context`'s config default. `optional`
    /// fixes exactly this, mirroring `include_components`'s precedent above:
    /// the assertion is that a real 0.0 and a real absence are now
    /// DISTINGUISHABLE after the JSON -> BrainContextRequest conversion, not
    /// that a ranking changed.
    #[test]
    fn explicit_zero_weight_semantic_survives_as_distinct_from_absent() {
        let absent = serde_json::json!({ "seeds": ["x"] });
        assert_eq!(
            brain_context_request(&absent).weight_semantic,
            None,
            "an absent weight_semantic must arrive as None, so the tool's config default governs"
        );

        let explicit_zero = serde_json::json!({ "seeds": ["x"], "weight_semantic": 0.0 });
        assert_eq!(
            brain_context_request(&explicit_zero).weight_semantic,
            Some(0.0),
            "an explicit 0.0 (what --no-embed sends) must survive as Some(0.0), distinct \
             from None — a plain (non-optional) double could not tell these apart, which \
             is exactly how --no-embed was silently ignored on this route"
        );

        let explicit_nonzero = serde_json::json!({ "seeds": ["x"], "weight_semantic": 0.5 });
        assert_eq!(
            brain_context_request(&explicit_nonzero).weight_semantic,
            Some(0.5)
        );
    }
}
