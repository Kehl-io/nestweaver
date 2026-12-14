use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

use nestweaver_engine::{
    BrainContextResult, BrainNode, HybridSearchConfig, build_brain_context_hybrid,
};

use crate::error::ApiError;
use crate::routes::context::{CONTEXT_READ_BUDGET, MAX_CONTEXT_SEEDS, context_read_boundary};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct LlmQueryRequest {
    pub query: String,
    #[serde(default = "default_token_budget")]
    pub token_budget: usize,
}

fn default_token_budget() -> usize {
    4000
}

/// A query token that was not used as a seed, with the reason it was left out.
#[derive(Debug, Serialize)]
struct DroppedToken {
    token: String,
    reason: &'static str,
}

pub async fn query(
    State(state): State<Arc<AppState>>,
    Json(body): Json<LlmQueryRequest>,
) -> Result<Response, ApiError> {
    run_query(state, body, CONTEXT_READ_BUDGET).await
}

/// [`query`] with the read budget supplied, so a test can inject a short one
/// (nw-39mx). The engine call runs off the async runtime and inside the same
/// read-deadline boundary as `/api/v1/brain/context`.
async fn run_query(
    state: Arc<AppState>,
    body: LlmQueryRequest,
    budget: Duration,
) -> Result<Response, ApiError> {
    let (seeds, mut dropped) = extract_query_seeds(&body.query);
    if seeds.is_empty() {
        return Err(ApiError::bad_request(no_seed_message(&dropped)));
    }

    let read_state = state.clone();
    let read_seeds = seeds.clone();
    let (mut context, unresolved) = crate::rank_events::with_rank_event(&state, move || {
        let state = read_state;
        // Admission can write; complete any derivation publication before the
        // cancellable read, as the context routes do (nw-39mx).
        state.admit_vault_derivation()?;
        context_read_boundary(
            &state.store,
            Instant::now() + budget,
            read_seeds.len(),
            || {
                let config = HybridSearchConfig::default();
                match build_brain_context_hybrid(
                    &state.store,
                    &read_seeds,
                    state.tantivy.as_deref(),
                    &config,
                    None,
                    None,
                ) {
                    Ok(context) => Ok((context, false)),
                    // A name that resolved nothing is an empty context, as a
                    // vault workspace is on `/api/v1/brain/context`.
                    // Embedding-identity, PageRank publication, and
                    // cancellation failures stay errors.
                    Err(err) if unresolved_seed_error(&err) => Ok((
                        BrainContextResult {
                            unresolved_seeds: read_seeds.clone(),
                            ..Default::default()
                        },
                        true,
                    )),
                    Err(err) => Err(map_context_engine_error(err)),
                }
            },
        )
    })
    .await?;
    // This route supplies no embedder. Say so for a completed result and for
    // an unresolved seed. Do not rewrite an engine error into
    // `web_surface_unsupported`, and do not tell the caller to rebuild
    // embeddings. Inference, pipeline, and artifact failures on an Ok result
    // keep their own reasons.
    disclose_web_semantic_surface(&mut context);
    let (tokens_used, truncated) = apply_token_budget(&mut context, body.token_budget);

    let mut explanation = format!(
        "Keyword extraction fallback: extracted {} seeds from query",
        seeds.len()
    );
    append_dropped(&mut explanation, &dropped);
    if unresolved {
        explanation.push_str(" (no matching symbols found)");
    }

    let context = serde_json::to_value(&context)?;
    // Bound the echo, as the seeds are bounded. The explanation above states
    // the full distinct count.
    let dropped_truncated = dropped.len() > MAX_CONTEXT_SEEDS;
    dropped.truncate(MAX_CONTEXT_SEEDS);
    let mut payload = json!({
        "seeds": seeds,
        "dropped_tokens": dropped,
        "explanation": explanation,
        "token_budget": body.token_budget,
        "tokens_used": tokens_used,
        "truncated": truncated,
        "truncated_by": if truncated { Some("token_budget") } else { None::<&str> },
        "context": context,
    });
    if dropped_truncated {
        payload["dropped_tokens_truncated"] = json!(true);
    }
    Ok(Json(payload).into_response())
}

/// Function words that are not identifier seeds. Short names such as `id`
/// and `api` stay. A question like "how does the auth work" must not turn
/// "how" or "the" into an ambiguous-seed 400.
const QUERY_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "does", "for", "from", "how", "in", "is",
    "it", "of", "on", "or", "the", "to", "what", "when", "where", "which", "who", "why", "with",
];

/// Keep every token that can be an identifier, including short ones (`id`,
/// `api`). Single-character tokens and function words are not seeds.
///
/// Seeds are deduplicated (case-sensitive, first occurrence wins) and capped
/// at [`MAX_CONTEXT_SEEDS`], as the context routes bound theirs. A natural
/// language query degrades instead of being refused: distinct tokens past the
/// cap are reported in `dropped` with reason `over_seed_limit`. A repeat of a
/// token already used is not reported (nw-39mx).
fn extract_query_seeds(query: &str) -> (Vec<String>, Vec<DroppedToken>) {
    let mut seeds = Vec::new();
    let mut dropped = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // A repeated dropped token is reported once per reason.
    let mut seen_dropped = std::collections::HashSet::new();
    for word in query.split_whitespace() {
        // Strip surrounding punctuation so natural-language questions seed
        // resolvable names ("what is main?" -> "main", not "main?", which
        // matches nothing). Interior characters are kept — identifiers
        // legitimately contain `_`, `::`, etc.
        let token = word
            .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_'))
            .to_string();
        if token.is_empty() {
            continue;
        }
        if token.chars().count() < 2 {
            if seen_dropped.insert((token.clone(), "single_character")) {
                dropped.push(DroppedToken {
                    token,
                    reason: "single_character",
                });
            }
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if QUERY_STOPWORDS.contains(&lower.as_str()) {
            if seen_dropped.insert((token.clone(), "stopword")) {
                dropped.push(DroppedToken {
                    token,
                    reason: "stopword",
                });
            }
            continue;
        }
        if !seen.insert(token.clone()) {
            continue;
        }
        if seeds.len() >= MAX_CONTEXT_SEEDS {
            dropped.push(DroppedToken {
                token,
                reason: "over_seed_limit",
            });
            continue;
        }
        seeds.push(token);
    }
    (seeds, dropped)
}

fn no_seed_message(dropped: &[DroppedToken]) -> String {
    if dropped.is_empty() {
        return "No identifier seeds found in query".to_string();
    }
    format!(
        "No identifier seeds found in query; dropped single-character tokens because they are not used as seeds: {}",
        dropped
            .iter()
            .map(|token| token.token.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn append_dropped(explanation: &mut String, dropped: &[DroppedToken]) {
    let over_limit = dropped
        .iter()
        .filter(|token| token.reason == "over_seed_limit")
        .count();
    let others: Vec<&str> = dropped
        .iter()
        .filter(|token| token.reason != "over_seed_limit")
        .map(|token| token.token.as_str())
        .collect();
    if !others.is_empty() {
        explanation.push_str(&format!(
            "; {} dropped tokens that are not used as seeds (single characters and stopwords): ",
            others.len()
        ));
        let shown = others.len().min(MAX_CONTEXT_SEEDS);
        explanation.push_str(&others[..shown].join(", "));
        if others.len() > shown {
            explanation.push_str(&format!(", and {} more", others.len() - shown));
        }
    }
    if over_limit > 0 {
        explanation.push_str(&format!(
            "; {over_limit} distinct tokens beyond the {MAX_CONTEXT_SEEDS}-seed limit were not used as seeds"
        ));
    }
}

fn unresolved_seed_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.to_string().contains("No seeds resolved"))
}

/// Same classification as `/api/v1/brain/context`: empty containers, missing
/// and ambiguous seeds, then [`ApiError::from_context_read`] for
/// embedding-identity, PageRank publication, and cancellation.
fn map_context_engine_error(err: anyhow::Error) -> ApiError {
    let message = err.to_string();
    if let Some(engine) = err
        .chain()
        .map(|cause| cause.to_string())
        .find(|text| text.contains(nestweaver_engine::query::EMPTY_SEED_CONTAINER))
    {
        let mut remedies = Vec::new();
        if engine.contains(" has no notes") {
            remedies
                .push("a seed names a vault with no notes: add notes to the vault and refresh it");
        }
        if engine.contains(" has no indexed symbols") {
            remedies.push("a seed names a repository with no indexed symbols: re-index it");
        }
        let message = remedies.join("; ");
        return ApiError::conflict_with_body(
            message.clone(),
            serde_json::json!({
                "error": "seed container is empty",
                "status": "empty",
                "message": message,
            }),
        );
    }
    if message.contains("No matching symbols")
        || message.contains("No symbols found")
        || message.contains("No seeds resolved")
    {
        return ApiError::not_found("no matching context seeds");
    }
    if message.contains("Ambiguous") {
        return ApiError::bad_request("ambiguous context seed");
    }
    ApiError::from_context_read(err)
}

/// Replace the engine's no-embedder `model_unavailable` placeholder.
///
/// A result that already names some other semantic failure — inference,
/// pipeline, or artifact — is left alone. Those are real retrieval failures.
/// `model_unavailable` from this route is not: the handler never passes an
/// embedder, so the engine never attempted to load one.
fn disclose_web_semantic_surface(result: &mut BrainContextResult) {
    if semantic_failure_is_real(result) {
        return;
    }
    result.semantic_applied = false;
    result.semantic_unavailable = Some(serde_json::json!({
        "component": "semantic",
        "reason": "web_surface_unsupported",
        "stage": "route_capability",
        "remediation": "Use a configured CLI or MCP surface for semantic context."
    }));
    if !result
        .degraded_components
        .iter()
        .any(|component| component == "semantic")
    {
        result.degraded_components.push("semantic".into());
    }
}

fn semantic_failure_is_real(result: &BrainContextResult) -> bool {
    if result.semantic_applied {
        return true;
    }
    result
        .semantic_unavailable
        .as_ref()
        .and_then(|detail| detail.get("reason"))
        .and_then(|reason| reason.as_str())
        .is_some_and(|reason| reason != "model_unavailable")
}

/// Detailed-node token estimate, matching `nestweaver_mcp::tools::render_cost`
/// with `concise = false`: this route serializes uid, kind, title, location,
/// and relevance. Seeds are charged first because the response always includes
/// them. The engine then pins those same nodes at the front of `connected`.
/// Skip over-budget pinned copies so later neighbors can fill the budget.
/// Only an omitted original seed or neighbor counts as truncation.
fn apply_token_budget(context: &mut BrainContextResult, budget: usize) -> (usize, bool) {
    let mut used = 0usize;
    let pinned_seed_uids: std::collections::HashSet<String> =
        context.seeds.iter().map(|node| node.uid.clone()).collect();
    let seeds_truncated = take_within_budget(&mut context.seeds, budget, &mut used);
    let connected_truncated =
        take_connected_within_budget(&mut context.connected, budget, &mut used, &pinned_seed_uids);
    (used, seeds_truncated || connected_truncated)
}

fn node_token_cost(node: &BrainNode) -> usize {
    (node.uid.len() + node.title.len() + node.kind.len() + node.location.len() + 10 + 80)
        .div_ceil(4)
}

fn take_within_budget(nodes: &mut Vec<BrainNode>, budget: usize, used: &mut usize) -> bool {
    let mut taken = 0usize;
    for node in nodes.iter() {
        let cost = node_token_cost(node);
        if used.saturating_add(cost) > budget {
            break;
        }
        *used += cost;
        taken += 1;
    }
    let truncated = taken < nodes.len();
    nodes.truncate(taken);
    truncated
}

fn take_connected_within_budget(
    nodes: &mut Vec<BrainNode>,
    budget: usize,
    used: &mut usize,
    pinned_seed_uids: &std::collections::HashSet<String>,
) -> bool {
    let mut kept = Vec::with_capacity(nodes.len());
    let mut truncated = false;
    for node in std::mem::take(nodes) {
        let cost = node_token_cost(&node);
        if used.saturating_add(cost) > budget {
            if pinned_seed_uids.contains(&node.uid) {
                continue;
            }
            truncated = true;
            break;
        }
        *used += cost;
        kept.push(node);
    }
    *nodes = kept;
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use nestweaver_schema::{Repo, Symbol, SymbolKind, Visibility};
    use nestweaver_store::{GraphScope, GraphStore};

    async fn response_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    fn fixture_state() -> Arc<AppState> {
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_repo(&Repo {
                uid: "repo:test".into(),
                url: "https://example.com/test.git".into(),
                indexed_sha: "abc123".into(),
                staleness_commits_behind: 0,
                instance_id: String::new(),
                name: None,
                root_path: None,
            })
            .unwrap();
        for (uid, name) in [
            ("sym:test:greet", "greet"),
            ("sym:test:api", "api"),
            ("sym:test:id", "id"),
        ] {
            store
                .insert_symbol(&Symbol {
                    uid: uid.into(),
                    name: name.into(),
                    kind: SymbolKind::Function,
                    repo_uid: "repo:test".into(),
                    file_path: "src/main.js".into(),
                    start_line: 1,
                    end_line: 1,
                    signature: format!("function {name}()"),
                    summary: None,
                    content_hash: uid.into(),
                    embedding: None,
                    pagerank_score: Some(0.85),
                    is_entry_point: false,
                    entry_point_kind: None,
                    visibility: Visibility::Inferred,
                    type_info: None,
                    framework_hint: None,
                    canonical_id: None,
                })
                .unwrap();
        }
        store
            .compute_pagerank(0.85, 20, &GraphScope::code_only())
            .unwrap();
        AppState::new(store, None, std::path::PathBuf::from("/tmp/llm-query.lbug"))
    }

    fn assert_web_surface(payload: &serde_json::Value) {
        assert_eq!(payload["context"]["semantic_applied"], false);
        assert_eq!(
            payload["context"]["semantic_unavailable"]["reason"],
            "web_surface_unsupported"
        );
        assert_eq!(
            payload["context"]["semantic_unavailable"]["stage"],
            "route_capability"
        );
        let remedy = payload["context"]["semantic_unavailable"]["remediation"]
            .as_str()
            .unwrap();
        assert!(
            remedy.contains("CLI") && remedy.contains("MCP"),
            "{payload}"
        );
        assert!(
            !remedy.contains("rebuild") && !remedy.contains("verify"),
            "{payload}"
        );
        assert_ne!(
            payload["context"]["semantic_unavailable"]["reason"],
            "model_unavailable"
        );
        assert!(
            payload["context"]["degraded_components"]
                .as_array()
                .unwrap()
                .contains(&json!("semantic"))
        );
    }

    /// nw-39mx: seeds are capped after dedup, and the cap degrades instead of
    /// refusing.
    #[tokio::test]
    async fn llm_query_caps_seeds_after_dedup() {
        let distinct: Vec<String> = (0..101).map(|i| format!("tok{i}")).collect();
        let (seeds, dropped) = extract_query_seeds(&distinct.join(" "));
        assert_eq!(seeds.len(), MAX_CONTEXT_SEEDS);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].token, "tok100");
        assert_eq!(dropped[0].reason, "over_seed_limit");

        let repeated = vec!["greet"; 200].join(" ");
        let (seeds, dropped) = extract_query_seeds(&repeated);
        assert_eq!(seeds, ["greet"]);
        assert!(dropped.is_empty(), "{dropped:?}");
        // Case-sensitive: a different case is a different seed.
        let (seeds, _) = extract_query_seeds("greet Greet greet");
        assert_eq!(seeds, ["greet", "Greet"]);

        let response = query(
            State(fixture_state()),
            Json(LlmQueryRequest {
                query: distinct.join(" "),
                token_budget: 4000,
            }),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        let (status, payload) = response_json(response).await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        assert_eq!(
            payload["seeds"].as_array().unwrap().len(),
            MAX_CONTEXT_SEEDS
        );
        assert_eq!(payload["dropped_tokens"][0]["reason"], "over_seed_limit");
    }

    /// nw-39mx: a repeated dropped token is reported once.
    #[test]
    fn repeated_single_character_tokens_are_reported_once() {
        let (seeds, dropped) = extract_query_seeds("a a a b b the the greet");
        assert_eq!(seeds, ["greet"]);
        let echoed: Vec<(&str, &str)> = dropped
            .iter()
            .map(|token| (token.token.as_str(), token.reason))
            .collect();
        assert_eq!(
            echoed,
            [
                ("a", "single_character"),
                ("b", "single_character"),
                ("the", "stopword")
            ]
        );
    }

    /// nw-39mx: a huge query of distinct dropped tokens cannot inflate the echo.
    #[tokio::test]
    async fn a_huge_query_caps_the_dropped_token_echo() {
        // About 64 KiB of distinct tokens: the first MAX_CONTEXT_SEEDS become
        // seeds and every other one is dropped as `over_seed_limit`.
        let mut words: Vec<String> = Vec::new();
        let mut index = 0u32;
        while words.iter().map(|word| word.len() + 1).sum::<usize>() < 64 * 1024 {
            words.push(format!("tok{index}"));
            index += 1;
        }
        let distinct_over_limit = words.len() - MAX_CONTEXT_SEEDS;
        assert!(distinct_over_limit > MAX_CONTEXT_SEEDS);
        let response = query(
            State(fixture_state()),
            Json(LlmQueryRequest {
                query: words.join(" "),
                token_budget: 4000,
            }),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        let (status, payload) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            payload["dropped_tokens"].as_array().unwrap().len() <= MAX_CONTEXT_SEEDS,
            "the echo must stay bounded"
        );
        assert_eq!(payload["dropped_tokens_truncated"], true);
        assert!(
            payload["explanation"]
                .as_str()
                .unwrap()
                .contains(&format!("{distinct_over_limit} distinct tokens beyond")),
            "the explanation keeps the full count"
        );
    }

    /// nw-39mx: the llm route admits vault derivation before reading, as the
    /// context routes do.
    #[tokio::test]
    async fn llm_query_admits_vault_derivation_before_reading() {
        let state = fixture_state();
        state
            .store
            .insert_vault(&nestweaver_schema::Vault {
                uid: "vlt:pending".into(),
                name: "pending".into(),
                root_path: std::env::temp_dir()
                    .join("llm-query-pending-vault")
                    .to_string_lossy()
                    .into_owned(),
                instance_id: "test".into(),
            })
            .unwrap();
        let _ = state
            .vault_derivation
            .set(crate::state::VaultDerivationHttp {
                data_instance_id: "test-instance".to_string(),
                read_only: false,
                max_note_bytes: 1 << 20,
                snapshot_derivation: None,
            });
        // A registered vault with no publication identity cannot be admitted.
        let error = query(
            State(state),
            Json(LlmQueryRequest {
                query: "greet api".into(),
                token_budget: 4000,
            }),
        )
        .await
        .expect_err("an unadmitted vault derivation must refuse the read");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// nw-39mx: the engine call runs under the read deadline (504 on expiry).
    #[tokio::test]
    async fn llm_query_read_deadline_returns_a_retryable_504() {
        let error = run_query(
            fixture_state(),
            LlmQueryRequest {
                query: "greet api".into(),
                token_budget: 4000,
            },
            Duration::ZERO,
        )
        .await
        .expect_err("an expired read budget must fail the request");
        assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(response.headers().get("retry-after").unwrap(), "1");
    }

    #[tokio::test]
    async fn llm_query_discloses_web_surface_and_honours_token_budget() {
        let state = fixture_state();

        let wide = query(
            State(state.clone()),
            Json(LlmQueryRequest {
                query: "a api id greet".into(),
                token_budget: 4000,
            }),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        let (status, wide) = response_json(wide).await;
        assert_eq!(status, StatusCode::OK, "{wide}");
        let seeds: Vec<&str> = wide["seeds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|seed| seed.as_str().unwrap())
            .collect();
        assert_eq!(seeds, ["api", "id", "greet"], "{wide}");
        let (question, _) = extract_query_seeds("How does the auth work");
        assert_eq!(question, ["auth", "work"]);
        assert_eq!(wide["dropped_tokens"][0]["token"], "a");
        assert_eq!(wide["dropped_tokens"][0]["reason"], "single_character");
        assert!(
            wide["explanation"]
                .as_str()
                .unwrap()
                .contains("single characters and stopwords"),
            "{wide}"
        );
        assert_web_surface(&wide);
        let wide_nodes = wide["context"]["seeds"].as_array().unwrap().len()
            + wide["context"]["connected"].as_array().unwrap().len();
        assert!(wide_nodes > 0, "resolved identifiers should render: {wide}");
        assert_eq!(wide["truncated"], false, "{wide}");
        assert!(wide["truncated_by"].is_null(), "{wide}");
        let wide_used = wide["tokens_used"].as_u64().unwrap();
        assert!(wide_used > 0 && wide_used <= 4000, "{wide}");
        assert_eq!(wide["token_budget"], 4000);

        let tight = query(
            State(state),
            Json(LlmQueryRequest {
                query: "a api id greet".into(),
                token_budget: 1,
            }),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        let (status, tight) = response_json(tight).await;
        assert_eq!(status, StatusCode::OK, "{tight}");
        assert_web_surface(&tight);
        let tight_nodes = tight["context"]["seeds"].as_array().unwrap().len()
            + tight["context"]["connected"].as_array().unwrap().len();
        assert!(
            tight_nodes < wide_nodes,
            "token_budget must drop nodes: wide={wide_nodes} tight={tight_nodes} {tight}"
        );
        assert_eq!(tight["truncated"], true, "{tight}");
        assert_eq!(tight["truncated_by"], "token_budget", "{tight}");
        assert!(tight["tokens_used"].as_u64().unwrap() <= 1, "{tight}");
        assert_eq!(tight["token_budget"], 1);

        let refused = query(
            State(fixture_state()),
            Json(LlmQueryRequest {
                query: "a b c".into(),
                token_budget: 4000,
            }),
        )
        .await
        .expect_err("single-character queries have no identifier seeds");
        let (status, body) = response_json(refused.into_response()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("single-character"), "{body}");
        assert!(!error.contains("longer than 3"), "{body}");

        let mut real_failure = BrainContextResult {
            semantic_applied: false,
            semantic_unavailable: Some(json!({
                "component": "semantic",
                "reason": "query_inference_failed",
                "stage": "query_inference",
                "remediation": "verify the configured embedding model and vector artifacts, then retry or rebuild embeddings"
            })),
            degraded_components: vec!["semantic".into()],
            ..Default::default()
        };
        let preserved = real_failure.semantic_unavailable.clone();
        disclose_web_semantic_surface(&mut real_failure);
        assert_eq!(real_failure.semantic_unavailable, preserved);

        let mut missing_model = BrainContextResult {
            semantic_unavailable: Some(json!({
                "reason": "model_unavailable",
                "stage": "model_load",
                "remediation": "verify the configured embedding model and vector artifacts, then retry or rebuild embeddings"
            })),
            ..Default::default()
        };
        disclose_web_semantic_surface(&mut missing_model);
        assert_eq!(
            missing_model.semantic_unavailable.as_ref().unwrap()["reason"],
            "web_surface_unsupported"
        );
        assert!(
            !missing_model.semantic_unavailable.as_ref().unwrap()["remediation"]
                .as_str()
                .unwrap()
                .contains("rebuild")
        );

        let unresolved = query(
            State(fixture_state()),
            Json(LlmQueryRequest {
                query: "missingidentifier".into(),
                token_budget: 4000,
            }),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
        let (status, unresolved) = response_json(unresolved).await;
        assert_eq!(status, StatusCode::OK, "{unresolved}");
        assert_web_surface(&unresolved);
        assert!(
            unresolved["explanation"]
                .as_str()
                .unwrap()
                .contains("no matching symbols found"),
            "{unresolved}"
        );

        // nw-39mx: the handler now applies its own read deadline inside
        // `context_read_boundary`, so an expired budget is injected here.
        let expired = run_query(
            fixture_state(),
            LlmQueryRequest {
                query: "greet".into(),
                token_budget: 4000,
            },
            Duration::ZERO,
        )
        .await;
        let expired = expired.expect_err("a cancellation error stays an error");
        let (status, expired) = response_json(expired.into_response()).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{expired}");
        assert_eq!(expired["error"], "context_timeout", "{expired}");
        assert!(
            !expired.to_string().contains("web_surface_unsupported"),
            "{expired}"
        );

        let identity = map_context_engine_error(anyhow::Error::new(
            nestweaver_store::StoreError::EmbeddingIdentityUnreadable {
                detail: "model hash mismatch".into(),
            },
        ));
        assert_eq!(identity.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            identity.message.contains("embedding identity"),
            "{}",
            identity.message
        );
        assert!(!identity.message.contains("web_surface_unsupported"));

        let publication = map_context_engine_error(anyhow::Error::new(
            nestweaver_store::StoreError::RankingUnavailable,
        ));
        assert_eq!(publication.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            publication.message.contains("index publication"),
            "{}",
            publication.message
        );
        assert!(!publication.message.contains("web_surface_unsupported"));

        let seed = budget_node("sym:seed", &"S".repeat(40));
        let neighbor = budget_node("sym:later", "n");
        let seed_cost = node_token_cost(&seed);
        let neighbor_cost = node_token_cost(&neighbor);
        assert!(
            seed_cost > neighbor_cost,
            "the pinned copy must be the node that does not fit"
        );
        let mut budgeted = BrainContextResult {
            seeds: vec![seed.clone()],
            connected: vec![seed.clone(), neighbor.clone()],
            ..Default::default()
        };
        let budget = seed_cost + neighbor_cost;
        let (used, truncated) = apply_token_budget(&mut budgeted, budget);
        assert_eq!(budgeted.seeds.len(), 1, "seeds stay charged");
        assert_eq!(
            budgeted
                .connected
                .iter()
                .map(|node| node.uid.as_str())
                .collect::<Vec<_>>(),
            vec![neighbor.uid.as_str()],
            "the pinned seed copy must not crowd out the later neighbor"
        );
        assert_eq!(used, budget);
        assert!(
            !truncated,
            "a budget that fits the seed and the later neighbor is not truncated"
        );
    }

    fn budget_node(uid: &str, title: &str) -> BrainNode {
        BrainNode {
            uid: uid.into(),
            kind: "function".into(),
            title: title.into(),
            location: "src/a.rs:1".into(),
            relevance: 1.0,
            inline_body: None,
            body_complete: true,
        }
    }

    #[test]
    fn oversized_seed_leaves_room_for_ranked_neighbors() {
        let oversized = budget_node("sym:oversized", &"S".repeat(400));
        let neighbor = budget_node("sym:neighbor", "n");
        let cost = node_token_cost(&neighbor);
        for budget in [cost - 1, cost] {
            let mut context = BrainContextResult {
                seeds: vec![oversized.clone()],
                connected: vec![oversized.clone(), neighbor.clone()],
                ..Default::default()
            };
            let (used, truncated) = apply_token_budget(&mut context, budget);
            assert!(truncated);
            assert!(context.seeds.is_empty());
            if budget == cost {
                assert_eq!(used, cost);
                assert_eq!(context.connected.len(), 1);
                assert_eq!(context.connected[0].uid, neighbor.uid);
            } else {
                assert_eq!(used, 0);
                assert!(context.connected.is_empty());
            }
        }

        let mut context = BrainContextResult {
            connected: vec![oversized, neighbor],
            ..Default::default()
        };
        assert_eq!(apply_token_budget(&mut context, cost), (0, true));
        assert!(
            context.connected.is_empty(),
            "ordinary ranking keeps its prefix"
        );
    }
}
