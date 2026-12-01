use std::collections::HashSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use nestweaver_engine::manifest::without_force_index_advice;
use serde::Deserialize;
use serde_json::json;

use crate::error::ApiError;
use crate::rank_events::with_rank_event;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct RepoListParams {
    pub workspace: Option<String>,
    pub scope: Option<String>,
}

pub async fn list_repos(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RepoListParams>,
) -> Result<Response, ApiError> {
    tokio::task::spawn_blocking(move || {
        use crate::routes::workspaces::{WorkspaceKind, resolve_workspace, workspace_param};

        let workspace = resolve_workspace(
            &state.store,
            workspace_param(params.workspace.as_deref(), params.scope.as_deref()),
        )?;
        let mut repos = nestweaver_engine::list_repos(&state.store, None)?;
        match workspace.kind {
            WorkspaceKind::All => {}
            WorkspaceKind::Repo => {
                repos.retain(|repo| workspace.uid.as_deref() == Some(repo.uid.as_str()));
            }
            WorkspaceKind::Project => {
                let members: HashSet<String> = state
                    .store
                    .project_display_repo_uids(workspace.uid.as_deref().unwrap_or_default())?
                    .into_iter()
                    .collect();
                repos.retain(|repo| members.contains(&repo.uid));
            }
            WorkspaceKind::Vault => repos.clear(),
        }
        // Scope cheap local membership reads before source freshness work.
        let freshness = state.repo_freshness(&repos);
        let payload = repos
            .iter()
            .map(|repo| {
                let mut value = serde_json::to_value(repo)?;
                value["freshness"] = serde_json::to_value(freshness.get(&repo.uid))?;
                Ok(value)
            })
            .collect::<Result<Vec<serde_json::Value>, serde_json::Error>>()?;
        Ok(Json(payload).into_response())
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

pub async fn list_services(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let services = nestweaver_engine::list_services(&state.store, None)?;
    let json = serde_json::to_value(&services)?;
    Ok(Json(json).into_response())
}

#[derive(Deserialize)]
pub struct RepoMapParams {
    pub budget: Option<usize>,
}

pub async fn repo_map(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RepoMapParams>,
) -> Result<Response, ApiError> {
    let budget = params.budget.unwrap_or(2000);
    // `generate_repo_map` ranks symbols by PageRank and can trigger the lazy
    // compute, so run it off the async runtime and emit `pagerank:recomputed`
    // if a (re)compute fired.
    let state2 = state.clone();
    with_rank_event(&state, move || {
        // Same contract as the ranked routes: a dirty index publication fails
        // the repo map closed — surface 503 "ranking unavailable", not a 500.
        let map = nestweaver_engine::generate_repo_map(&state2.store, budget)
            .map_err(ApiError::from_ranking)?;
        Ok(Json(json!({ "map": map })).into_response())
    })
    .await
}

pub async fn cross_repo_refs(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
) -> Result<Response, ApiError> {
    let refs = state.store.cross_repo_links(&uid)?;
    let json = serde_json::to_value(&refs)?;
    Ok(Json(json).into_response())
}

fn manifest_unavailable(
    state: &AppState,
    mut error: nestweaver_engine::manifest::ManifestUnavailable,
) -> Response {
    let mut rebuild = state.manifest_recovery.get().map(|runtime| {
        runtime.wake.notify_one();
        runtime.status()
    });
    if let Some(status) = &rebuild
        && let Some(source_error) = &status.error
        && error.retryable
        && source_error.reason
            == nestweaver_engine::manifest::ManifestUnavailableReason::SourceUnavailable
    {
        // A later retryable stale/pending generation must not hide a blocked
        // source failure, and must not prescribe `--force`. Recovery owns the
        // sidecar catch-up; generation can advance while the source error is
        // still the operator-relevant cause.
        error = source_error.clone();
    }
    if rebuild.is_some() && error.retryable {
        // A watching coordinator owns sidecar catch-up. A 503 that still names
        // `--force` while recovery is installed tells the operator to smash a
        // generation the watcher is already going to rebuild.
        error.message = without_force_index_advice(&error.message);
    }
    // nw-637: the embedded `rebuild` status carries its OWN `error.message`
    // (the runtime's last recorded attempt), a sibling of the top-level
    // `error.message` stripped above but not the same field — stripping the
    // top level left this nested one untouched, so a live 503 still named
    // `--force` one level down. Same helper, same rationale: recovery, not
    // the operator, owns retrying this.
    if let Some(status) = &mut rebuild
        && let Some(rebuild_error) = &mut status.error
        && rebuild_error.retryable
    {
        rebuild_error.message = without_force_index_advice(&rebuild_error.message);
    }
    let retryable = error.retryable
        && rebuild.as_ref().is_some_and(|s| {
            matches!(
                s.state,
                "queued" | "running" | "retry_scheduled" | "deferred"
            )
        });
    let mut response = (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(json!({
        "code": error.code, "reason": error.reason, "actual_generation": error.actual_generation,
        "expected_generation": error.expected_generation, "retryable": retryable,
        "message": error.message, "rebuild": rebuild,
        "diagnostic_id": format!("manifest-{:?}", error.reason).to_lowercase(),
    }))).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    if retryable {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("2"),
        );
    }
    response
}

pub async fn suggest_links(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let state2 = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let generation = state2.store.graph_generation();
        let manifests = match nestweaver_engine::manifest::current_manifest_snapshot(
            &state2.store,
            &state2.db_path,
        ) {
            Ok(manifests) => manifests,
            Err(error) => return Ok(manifest_unavailable(&state2, error)),
        };
        let suggestions = nestweaver_engine::suggest_links(&state2.store, &manifests)?;
        if let Err(error) =
            nestweaver_engine::manifest::ensure_manifest_generation(&state2.store, generation)
        {
            return Ok(manifest_unavailable(&state2, error));
        }
        if nestweaver_engine::manifest::manifest_debt_revision(&state2.db_path)?.is_some() {
            return Ok(manifest_unavailable(
                &state2,
                nestweaver_engine::manifest::ManifestUnavailable::new(
                    nestweaver_engine::manifest::ManifestUnavailableReason::PendingSourceChange,
                    generation,
                    "manifest source changed while computing suggestions",
                ),
            ));
        }
        let mut body = json!({ "links": suggestions.links, "features": suggestions.features,
            "graph_generation": generation,
            "manifest_revision": state2.manifest_recovery.get().map(|s| s.status().revision),
        });
        // nw-705: name the repositories whose manifests could not be rebuilt.
        let failures = nestweaver_engine::manifest::manifest_failures_json(&state2.db_path);
        if failures.as_array().is_some_and(|rows| !rows.is_empty()) {
            body["manifest_failures"] = failures;
        }
        Ok(Json(body).into_response())
    })
    .await
    .map_err(|e| ApiError::from(anyhow::anyhow!("suggestions worker failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The repo-map route follows the same contract as the ranked routes: a
    /// dirty index publication surfaces as 503 "ranking unavailable", not a
    /// 500 and not a successful empty map.
    #[tokio::test]
    async fn repo_map_reports_ranking_unavailable_during_dirty_publication() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        std::fs::write(format!("{}.index-dirty", db_path.display()), b"dirty").unwrap();
        let state = AppState::new(store, None, db_path);

        let error = match repo_map(State(state), Query(RepoMapParams { budget: None })).await {
            Ok(_) => panic!("a dirty publication must not render a successful repo map"),
            Err(error) => error,
        };

        assert_eq!(error.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            error.message.contains("ranking"),
            "the error must name ranking as unavailable: {}",
            error.message
        );
    }

    /// nw-705: `suggest-links` answers from the repos whose manifests are
    /// current and names the one the rebuild refused, with its remedy.
    #[tokio::test]
    async fn suggest_links_names_a_repo_whose_manifest_was_refused() {
        use nestweaver_engine::manifest;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let mut repos = Vec::new();
        for uid in ["repo:alpha", "repo:beta"] {
            let repo = nestweaver_schema::Repo {
                uid: uid.into(),
                url: format!("file:///src/{uid}"),
                indexed_sha: "sha".into(),
                staleness_commits_behind: 0,
                instance_id: "default".into(),
                name: None,
                root_path: None,
            };
            store.insert_repo(&repo).unwrap();
            repos.push(repo);
        }
        manifest::save_manifest_snapshot_for_db(
            &manifest::ManifestSnapshot {
                repos: std::collections::HashMap::from([(
                    "repo:alpha".to_string(),
                    nestweaver_engine::ManifestInfo::default(),
                )]),
                failures: vec![manifest::ManifestRepoFailure::new(
                    &repos[1],
                    "invalid package.json".to_string(),
                )],
            },
            &store,
            &db_path,
        )
        .unwrap();
        let state = AppState::new(store, None, db_path);

        let Ok(response) = suggest_links(State(state)).await else {
            panic!("suggest-links failed");
        };
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let failures = body["manifest_failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1, "{body}");
        assert_eq!(failures[0]["repo_uid"], "repo:beta");
        // The root /src/repo:beta does not exist: restore or remove it.
        let remedy = failures[0]["remedy"].as_str().unwrap();
        assert!(
            remedy.contains("nestweaver remove-repo repo:beta"),
            "{remedy}"
        );
    }

    #[tokio::test]
    async fn blocked_source_failure_overrides_later_retryable_stale_generation() {
        use nestweaver_engine::manifest::{
            ManifestRecoveryRuntime, ManifestUnavailable, ManifestUnavailableReason,
        };
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let generation = store.graph_generation();
        let state = AppState::new(store, None, db_path);
        let runtime = Arc::new(ManifestRecoveryRuntime::default());
        runtime.publish(
            "blocked",
            0,
            None,
            Some(ManifestUnavailable::new(
                ManifestUnavailableReason::SourceUnavailable,
                generation,
                "repo:default:fixture: go.mod: unsupported Go module directive this",
            )),
        );
        assert!(state.manifest_recovery.set(runtime).is_ok());
        let mut stale = ManifestUnavailable::new(
            ManifestUnavailableReason::StaleGeneration,
            generation + 2,
            "repo_manifest stale artifact generation 4, expected 6; re-index with `nestweaver index --repo <path> --force`",
        );
        stale.actual_generation = Some(generation);
        let response = manifest_unavailable(&state, stale);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["reason"], "source_unavailable");
        let message = payload["message"].as_str().unwrap_or_default();
        assert!(
            !message.to_ascii_lowercase().contains("force"),
            "blocked source recovery must not prescribe --force: {payload}"
        );
        assert!(
            message.contains("go.mod"),
            "operator-relevant source failure must remain visible: {payload}"
        );
    }

    #[tokio::test]
    async fn ready_recovery_does_not_prescribe_force_for_stale_generation() {
        use nestweaver_engine::manifest::{
            ManifestRecoveryRuntime, ManifestUnavailable, ManifestUnavailableReason,
        };
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let generation = store.graph_generation();
        let state = AppState::new(store, None, db_path);
        let runtime = Arc::new(ManifestRecoveryRuntime::default());
        runtime.publish("ready", 0, None, None);
        assert!(state.manifest_recovery.set(runtime).is_ok());
        let mut stale = ManifestUnavailable::new(
            ManifestUnavailableReason::StaleGeneration,
            generation + 1,
            "repo_manifest stale artifact generation 16, expected 17; re-index with `nestweaver index --repo <path> --force`",
        );
        stale.actual_generation = Some(generation);
        let response = manifest_unavailable(&state, stale);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["reason"], "stale_generation");
        let message = payload["message"].as_str().unwrap_or_default();
        assert!(
            !message.to_ascii_lowercase().contains("force"),
            "watching recovery must not prescribe --force for a one-generation sidecar lag: {payload}"
        );
        assert!(
            message.contains("stale artifact generation"),
            "the operator still needs the stale generation numbers: {payload}"
        );
    }

    /// nw-637: the top-level message has `--force` stripped, but the runtime
    /// status embedded as `rebuild` in the same 503 body carries its OWN
    /// `error.message` (the last attempt the watching recovery loop
    /// recorded) which was not passed through the same stripper. Live
    /// evidence 2026-09-23: nested `rebuild.error.message` still read
    /// "...; re-index with `nestweaver index --repo <path> --force`" 2/2
    /// runs even though the top-level message was already clean.
    #[tokio::test]
    async fn nested_rebuild_error_does_not_prescribe_force_for_stale_generation() {
        use nestweaver_engine::manifest::{
            ManifestRecoveryRuntime, ManifestUnavailable, ManifestUnavailableReason,
        };
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let generation = store.graph_generation();
        let state = AppState::new(store, None, db_path);
        let runtime = Arc::new(ManifestRecoveryRuntime::default());
        // The runtime's own last-attempt error is the same retryable stale
        // generation shape, and still carries the raw --force template —
        // this is what the daemon-side recovery loop actually publishes.
        runtime.publish(
            "retry_scheduled",
            1,
            Some(2),
            Some(ManifestUnavailable::new(
                ManifestUnavailableReason::StaleGeneration,
                generation + 1,
                "repo_manifest stale artifact generation 16, expected 17; re-index with `nestweaver index --repo <path> --force`",
            )),
        );
        assert!(state.manifest_recovery.set(runtime).is_ok());
        let mut stale = ManifestUnavailable::new(
            ManifestUnavailableReason::StaleGeneration,
            generation + 1,
            "repo_manifest stale artifact generation 16, expected 17; re-index with `nestweaver index --repo <path> --force`",
        );
        stale.actual_generation = Some(generation);
        let response = manifest_unavailable(&state, stale);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let top_message = payload["message"].as_str().unwrap_or_default();
        assert!(
            !top_message.to_ascii_lowercase().contains("force"),
            "top-level message must stay clean: {payload}"
        );
        let nested_message = payload["rebuild"]["error"]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            !nested_message.to_ascii_lowercase().contains("force"),
            "nested rebuild.error.message must not prescribe --force either: {payload}"
        );
        assert!(
            nested_message.contains("stale artifact generation"),
            "the operator still needs the stale generation numbers in the nested error: {payload}"
        );
    }

    /// nw-637 COUNTERWEIGHT: a NON-retryable nested rebuild error (a blocked
    /// source failure, same shape `blocked_source_failure_overrides_...`
    /// uses for the top-level case) must keep its message byte-for-byte
    /// intact, `--force` phrase and all. Only a retryable attempt is a
    /// watcher's job to silently retry; a blocked source failure needs a
    /// human, and stripping its own remediation text would be a REGRESSION
    /// of the same shape nw-637 fixes for the retryable path, just aimed the
    /// other way.
    #[tokio::test]
    async fn nested_rebuild_error_keeps_a_non_retryable_message_intact() {
        use nestweaver_engine::manifest::{
            ManifestRecoveryRuntime, ManifestUnavailable, ManifestUnavailableReason,
        };
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let generation = store.graph_generation();
        let state = AppState::new(store, None, db_path);
        let runtime = Arc::new(ManifestRecoveryRuntime::default());
        let nested_message = "repo:default:fixture: go.mod: unsupported directive; re-index \
             with `nestweaver index --repo <path> --force` will not help until the module \
             directive is fixed";
        runtime.publish(
            "blocked",
            3,
            None,
            Some(ManifestUnavailable::new(
                ManifestUnavailableReason::SourceUnavailable,
                generation,
                nested_message,
            )),
        );
        assert!(state.manifest_recovery.set(runtime).is_ok());
        // Top-level error is Corrupt (non-retryable) so the earlier
        // SourceUnavailable-override branch (exercised by
        // `blocked_source_failure_overrides_later_retryable_stale_generation`)
        // never fires here — this test is specifically about the NESTED
        // error's own independent gating, not that override.
        let mut current = ManifestUnavailable::new(
            ManifestUnavailableReason::Corrupt,
            generation,
            "current artifact failure, unrelated to force advice",
        );
        current.actual_generation = Some(generation);
        let response = manifest_unavailable(&state, current);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let nested = payload["rebuild"]["error"]["message"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(
            nested, nested_message,
            "a non-retryable nested error must be left byte-for-byte intact, \
             --force phrase and all: {payload}"
        );
    }

    #[tokio::test]
    async fn current_artifact_integrity_failure_overrides_prior_source_failure() {
        use nestweaver_engine::manifest::{
            ManifestRecoveryRuntime, ManifestUnavailable, ManifestUnavailableReason,
        };
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let generation = store.graph_generation();
        let state = AppState::new(store, None, db_path);
        let runtime = Arc::new(ManifestRecoveryRuntime::default());
        runtime.publish(
            "blocked",
            0,
            None,
            Some(ManifestUnavailable::new(
                ManifestUnavailableReason::SourceUnavailable,
                generation,
                "earlier source failure",
            )),
        );
        assert!(state.manifest_recovery.set(runtime).is_ok());
        for (reason, wire_reason) in [
            (ManifestUnavailableReason::Corrupt, "corrupt"),
            (
                ManifestUnavailableReason::ForeignIdentity,
                "foreign_identity",
            ),
            (ManifestUnavailableReason::Incompatible, "incompatible"),
        ] {
            let response = manifest_unavailable(
                &state,
                ManifestUnavailable::new(reason, generation, "current artifact failure"),
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(payload["reason"], wire_reason);
            assert_eq!(payload["message"], "current artifact failure");
        }
    }

    #[tokio::test]
    async fn suggest_links_does_not_trust_a_legacy_only_manifest_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        for (uid, url) in [
            ("repo:test:legacy-app", "https://example.test/legacy-app"),
            (
                "repo:test:legacy-dependency",
                "https://example.test/legacy-dependency",
            ),
        ] {
            store
                .insert_repo(&nestweaver_schema::Repo {
                    uid: uid.to_string(),
                    url: url.to_string(),
                    indexed_sha: "sha".to_string(),
                    staleness_commits_behind: 0,
                    instance_id: "test".to_string(),
                    name: None,
                    root_path: None,
                })
                .unwrap();
        }
        let manifests = std::collections::HashMap::from([
            (
                "repo:test:legacy-app".to_string(),
                nestweaver_engine::ManifestInfo {
                    package_name: Some("legacy-app-package".to_string()),
                    dependencies: vec!["legacy-dependency-package".to_string()],
                    entry_files: Vec::new(),
                    ..Default::default()
                },
            ),
            (
                "repo:test:legacy-dependency".to_string(),
                nestweaver_engine::ManifestInfo {
                    package_name: Some("legacy-dependency-package".to_string()),
                    dependencies: Vec::new(),
                    entry_files: Vec::new(),
                    ..Default::default()
                },
            ),
        ]);
        let legacy_path = db_path.with_extension("manifests.json");
        let canonical_path = nestweaver_engine::manifest_cache_path(&db_path);
        nestweaver_engine::save_manifest_cache(&manifests, &legacy_path).unwrap();
        assert!(!canonical_path.exists());
        let state = AppState::new(store, None, db_path);

        let response = suggest_links(State(state))
            .await
            .unwrap_or_else(|_| panic!("suggest_links endpoint failed"));
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let suggestions: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(suggestions["reason"], "missing");
        assert!(!canonical_path.exists());
        assert!(legacy_path.exists());
    }
}
