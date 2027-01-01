//! Admin REST API routes for NestWeaver server management.
//!
//! All routes under `/admin/api/` require the admin token via the
//! `AdminAuth` extractor. Covers repos, queue, drain/resume,
//! dead-letter, config reload, and full server status.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::{
    Json,
    extract::{FromRef, FromRequestParts, Path, State},
    http::{StatusCode, request::Parts},
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::state::{AdminState, PendingDevice};
use nestweaver_engine::jobs::{JobQueue, QueueDepth, RunningJobInfo};
use std::sync::Mutex;

/// Shutdown-visible admission for an admin mutation.
///
/// Increment-before-check with sequential consistency gives the daemon drain
/// and this request a single order: either the drain observes this writer, or
/// this request observes shutdown and refuses before its first mutation.
struct AdminMutationAdmission {
    active_writes: Arc<std::sync::atomic::AtomicU32>,
}

impl AdminMutationAdmission {
    fn admit(state: &AdminState) -> Result<Self, (StatusCode, String)> {
        state.active_writes.fetch_add(1, Ordering::SeqCst);
        if state.shutdown_started.load(Ordering::SeqCst) {
            state.active_writes.fetch_sub(1, Ordering::SeqCst);
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "daemon is shutting down and is not accepting new admin mutations; retry against the daemon that starts next".to_string(),
            ));
        }
        Ok(Self {
            active_writes: Arc::clone(&state.active_writes),
        })
    }
}

impl Drop for AdminMutationAdmission {
    fn drop(&mut self) {
        // SeqCst, matching `admit`. The type's whole argument is that the drain
        // and this request share ONE total order; a weaker decrement here is
        // still correct on the counter alone, but it puts the release outside
        // the order the comment above appeals to and makes that argument
        // unverifiable by inspection.
        self.active_writes.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Run a durable admin mutation under an admission the TASK owns.
///
/// Ownership must not follow the HTTP request: dropping an axum request drops
/// its `JoinHandle`, not the spawned task, so a disconnected or aborted client
/// would otherwise release the admission while the mutation is still running
/// and let the drain observe zero with durable work in flight.
async fn run_owned_admin_mutation<F, Fut, T>(
    state: Arc<AdminState>,
    operation: F,
) -> Result<T, (StatusCode, String)>
where
    F: FnOnce(Arc<AdminState>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, (StatusCode, String)>> + Send,
    T: Send + 'static,
{
    let admission = AdminMutationAdmission::admit(&state)?;
    tokio::spawn(async move {
        let _admission = admission;
        operation(state).await
    })
    .await
    .map_err(|error| {
        // Log the payload; do not RETURN it. These routes previously unwound
        // into hyper, so nothing was echoed to the client. Owning the task
        // turns a panic into a response, and a panic message can carry
        // arbitrary internal state -- authenticated-only, but there is no
        // reason to hand it back.
        tracing::error!(%error, "admin mutation task panicked");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "admin mutation failed unexpectedly; see the daemon log".to_string(),
        )
    })?
}

// ── Shared job-queue access ────────────────────────────────────────────

/// RAII handle to a job-queue connection for an admin operation. Wraps either
/// the daemon's shared connection (held under its mutex) or a transient
/// fallback. Derefs to [`JobQueue`] so every call site is uniform.
pub(crate) enum JobQueueHandle<'a> {
    Shared(std::sync::MutexGuard<'a, JobQueue>),
    Owned(JobQueue),
}

impl std::ops::Deref for JobQueueHandle<'_> {
    type Target = JobQueue;
    fn deref(&self) -> &JobQueue {
        match self {
            JobQueueHandle::Shared(guard) => guard,
            JobQueueHandle::Owned(queue) => queue,
        }
    }
}

/// Acquire a job-queue handle for an admin operation. Uses the daemon's shared
/// connection when wired (server mode) — opening a *second* connection to the
/// same SQLite file races the worker's WAL checkpoint and crashes the daemon
/// with SIGBUS on macOS. Opens a transient connection only when no shared queue
/// is present (tests / non-server mode).
pub(crate) fn acquire_job_queue<'a>(
    shared: &'a Option<Arc<Mutex<JobQueue>>>,
    db_path: &std::path::Path,
) -> anyhow::Result<JobQueueHandle<'a>> {
    if let Some(shared) = shared {
        // nw-924: a panic while another thread held this mutex must not take
        // every admin route down for the rest of the process. The job queue is a
        // SQLite connection whose own transactions are atomic, and the worker and
        // lease reaper recover the same mutex, so recover the guard here too and
        // clear the poison flag so later callers lock normally.
        let guard = shared.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("admin: job queue mutex was poisoned; recovering the guard");
            shared.clear_poison();
            poisoned.into_inner()
        });
        return Ok(JobQueueHandle::Shared(guard));
    }
    let jobs_path = nestweaver_engine::sidecar_path(db_path, ".jobs.sqlite");
    Ok(JobQueueHandle::Owned(JobQueue::open(&jobs_path)?))
}

// ── Admin auth extractor ───────────────────────────────────────────────

/// Axum extractor that validates the admin token from the Authorization
/// header. Returns 401 if missing or invalid, and 429 with `Retry-After` once
/// the peer has spent the server's shared failed-authentication budget
/// (nw-oy9s).
pub struct AdminAuth;

impl<S> FromRequestParts<S> for AdminAuth
where
    S: Send + Sync,
    Arc<AdminState>: FromRef<S>,
{
    type Rejection = axum::response::Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        use axum::response::IntoResponse;

        let admin_state = Arc::<AdminState>::from_ref(state);
        let token = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(nestweaver_schema::http_auth::bearer_token);
        match token {
            Some(t)
                if t.as_bytes()
                    .ct_eq(admin_state.admin_token.as_bytes())
                    .into() =>
            {
                Ok(AdminAuth)
            }
            _ => {
                // The peer is the direct TCP peer the daemon attaches on both
                // listeners; without one (tests, embedders) every failure
                // shares one bucket.
                let peer = parts
                    .extensions
                    .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                    .map(|info| info.0.ip());
                if let Some(retry_after) = admin_state
                    .auth_failure_limiter
                    .as_ref()
                    .and_then(|limiter| limiter.record_failure(peer))
                {
                    return Err((
                        StatusCode::TOO_MANY_REQUESTS,
                        [(axum::http::header::RETRY_AFTER, retry_after.to_string())],
                        "too many failed authentication attempts",
                    )
                        .into_response());
                }
                Err((StatusCode::UNAUTHORIZED, "admin token required").into_response())
            }
        }
    }
}

/// Admin-gated Prometheus `/metrics` handler for the `/admin/api` router.
///
/// The admin router is nested onto the network-facing MCP listener, so its
/// `/metrics` (reachable at `/admin/api/metrics`) would otherwise leak
/// operational counters unauthenticated — every other admin route requires the
/// admin token, and this one now does too (S.5). The top-level `/metrics` on
/// the MCP listener is separately gated behind the query/admin bearer.
pub async fn metrics(_auth: AdminAuth) -> impl axum::response::IntoResponse {
    crate::routes::metrics::metrics_handler().await
}

// ── Response types ─────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct RepoInfo {
    pub id: String,
    pub url: String,
    pub name: String,
    pub status: String,
    pub indexed_sha: String,
    pub symbol_count: i64,
}

#[derive(Deserialize)]
pub struct AddRepoRequest {
    pub url: String,
    pub branch: Option<String>,
}

#[derive(Serialize)]
pub struct QueueInfo {
    pub depth: u32,
    pub drained: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_priority: Option<std::collections::HashMap<String, u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<Vec<RunningJobInfo>>,
}

#[derive(Serialize, Deserialize)]
pub struct DrainStatus {
    pub drained: bool,
    pub active_reads: u32,
    pub active_writes: u32,
}

#[derive(Serialize)]
pub struct RepoStats {
    pub total: usize,
    pub indexed: usize,
    pub stale: usize,
    pub dead_letter: usize,
}

#[derive(Serialize)]
pub struct SymbolStats {
    pub total: usize,
}

#[derive(Serialize)]
pub struct QueueStats {
    pub pending: u32,
    pub running: u32,
    pub dead_letter: usize,
}

/// Live client-connection counts shown on the admin dashboard. `grpc` is the
/// in-flight gRPC read+write count (a proxy for active clients); `mcp` is the
/// number of live MCP-over-HTTP sessions.
#[derive(Serialize)]
pub struct Connections {
    pub grpc: u32,
    pub mcp: u32,
}

#[derive(Serialize)]
pub struct AdminStatus {
    pub instance_id: String,
    pub uptime_seconds: u64,
    pub server_mode: bool,
    pub repo_count: usize,
    pub active_reads: u32,
    pub active_writes: u32,
    pub queue_depth: u32,
    pub drained: bool,
    pub version: String,
    /// Size of the brain database file in bytes. Used by the frontend
    /// Overview dashboard to display the database size.
    pub db_size_bytes: u64,
    /// Current write-gate holder, independent of the queued/claimed jobs.
    pub writer_operation: Option<String>,
    // Nested shapes expected by the React admin dashboard.
    pub repos: RepoStats,
    pub symbols: SymbolStats,
    pub queue: QueueStats,
    /// Live gRPC/MCP client-connection counts for the Overview dashboard.
    pub connections: Connections,
}

#[derive(Serialize)]
pub struct MessageResponse {
    pub message: String,
}

// ── Repo management ────────────────────────────────────────────────────

fn effective_admin_repo_name(repo: &nestweaver_schema::Repo) -> String {
    repo.name.clone().unwrap_or_else(|| {
        nestweaver_schema::repo_name(&repo.url).unwrap_or_else(|| repo.url.clone())
    })
}

/// GET /admin/api/repos — list repos with status and freshness.
pub async fn list_repos(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Vec<RepoInfo>>, (StatusCode, String)> {
    let store = state.daemon_store.clone();

    let repos = tokio::task::spawn_blocking(move || store.list_repos(None))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("task panicked: {e}"),
            )
        })?
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("list_repos failed: {e}"),
            )
        })?;

    let store = state.daemon_store.clone();
    let repo_infos = tokio::task::spawn_blocking(move || {
        let counts = store.symbol_counts_by_repo().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("symbol counts failed: {e}"),
            )
        })?;
        repos
            .into_iter()
            .map(|r| {
                let symbol_count = i64::try_from(counts.get(&r.uid).copied().unwrap_or(0))
                    .map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "symbol count exceeds i64".to_string(),
                        )
                    })?;
                let name = effective_admin_repo_name(&r);
                Ok(RepoInfo {
                    id: r.uid,
                    url: r.url,
                    name,
                    status: "indexed".to_string(),
                    indexed_sha: r.indexed_sha,
                    symbol_count,
                })
            })
            .collect::<Result<Vec<_>, (StatusCode, String)>>()
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    Ok(Json(repo_infos))
}

pub use nestweaver_engine::ssrf::config_repo_url_allowed;
/// SSRF helpers now live in `nestweaver_engine::ssrf` so the engine's
/// clone/fetch-time guard and this add-time gate share one implementation
/// (pure refactor — see nw-007). Re-export `config_repo_url_allowed` so existing
/// callers (`server.rs` config-repo enqueue) keep using
/// `nestweaver_web::routes::admin::config_repo_url_allowed`.
use nestweaver_engine::ssrf::{any_resolved_ip_is_internal, host_to_resolve, validate_repo_url};

/// POST /admin/api/repos — add a new repo.
pub async fn add_repo(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
    Json(req): Json<AddRepoRequest>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    run_owned_admin_mutation(state, move |state| add_repo_owned(state, req)).await
}

async fn add_repo_owned(
    state: Arc<AdminState>,
    mut req: AddRepoRequest,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    // Validate the URL scheme + host to prevent SSRF (file://, internal
    // hostnames, private/loopback IPs, alternate IPv4 encodings, IPv6-embedded
    // IPv4). See `validate_repo_url` — this part is pure (no DNS).
    validate_repo_url(&req.url).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    // SSRF defense-in-depth: for a DNS hostname (not a literal/encoded IP),
    // resolve it and reject if ANY resolved address is internal. Catches names
    // that point at internal IPs plus basic DNS-rebinding at add-time. The
    // lookup blocks, so it runs on a blocking thread (kept out of the pure
    // `validate_repo_url`).
    //
    // TOCTOU caveat: resolution happens here at add-time, so a name could later
    // re-resolve to an internal IP at fetch time. True fetch-time enforcement
    // (validating the connected IP when the indexer clones) is out of scope and
    // tracked separately.
    if let Some(host) = host_to_resolve(&req.url) {
        // nw-654: `state.resolver` rather than calling
        // `nestweaver_engine::ssrf::resolve_host` directly — production gets
        // the same real DNS lookup via `state::system_resolver()`, but a test
        // can inject a synthetic resolver instead of depending on live DNS.
        let resolver = state.resolver.clone();
        let resolved = tokio::task::spawn_blocking(move || resolver(&host))
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("task panicked: {e}"),
                )
            })?
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("rejected hostname: {e}")))?;
        if any_resolved_ip_is_internal(&resolved) {
            return Err((
                StatusCode::BAD_REQUEST,
                "rejected hostname: resolves to an internal address".to_string(),
            ));
        }
    }

    let _mutation_gate = match &state.write_gate {
        Some(gate) => Some(gate.lock("admin_add_repo").await),
        None => None,
    };
    // Persist admin-added repos into instance config FIRST so scheduler/webhook
    // allowlisting survives daemon restarts. If this fails, we never enqueue the
    // index job — the config is the source of truth for what should be indexed.
    if let Some(config_path) = state.config_path.clone() {
        let repo_url = req.url.clone();
        let branch = req.branch.clone();
        let config = tokio::task::spawn_blocking(move || {
            nestweaver_engine::append_repo_to_config_file(
                &config_path,
                &repo_url,
                branch.as_deref(),
            )?;
            nestweaver_engine::InstanceConfig::from_file(&config_path)
        })
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("task panicked: {e}"),
            )
        })?
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("persist repo config: {e}"),
            )
        })?;
        let next = nestweaver_engine::worker::runtime_repo_configs(&config);
        let id = nestweaver_engine::jobs::canonical_repo_id(&req.url);
        let settings = next
            .get(&id)
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "persisted repo was concurrently removed before admission".to_string(),
                )
            })?
            .clone();
        req.branch = settings.branch.clone();
        state
            .runtime_repo_configs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, settings);
    } else {
        state
            .runtime_repo_configs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                nestweaver_engine::jobs::canonical_repo_id(&req.url),
                nestweaver_engine::worker::RepoRuntimeConfig {
                    repo_type: nestweaver_engine::config::RepoType::Code,
                    policy: Default::default(),
                    branch: req.branch.clone(),
                },
            );
    }

    // Use the daemon's shared job-queue connection (or a transient fallback).
    let job_queue = state.job_queue.clone();
    let db_path = state.db_path.clone();
    let repo_url = req.url.clone();
    let branch = req.branch.clone();

    tokio::task::spawn_blocking(move || {
        let queue = acquire_job_queue(&job_queue, &db_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("open job queue: {e}"),
            )
        })?;
        let repo_id = nestweaver_engine::jobs::canonical_repo_id(&repo_url);
        if branch.is_none() {
            queue
                .clear_branch(&repo_id)
                .map_err(internal("clear configured branch"))?;
        }
        queue
            .upsert(
                &repo_id,
                &repo_url,
                nestweaver_engine::jobs::JobTrigger::Unindexed,
                branch.as_deref(),
            )
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("enqueue job: {e}"),
                )
            })?;
        Ok::<_, (StatusCode, String)>(())
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    // Update live scheduler so the new repo is polled without restart.
    if let Some(ref tx) = state.scheduler_tx {
        let repo_name = nestweaver_engine::pull::repo_name_from_url(&req.url);
        let _ = tx
            .send(nestweaver_engine::scheduler::SchedulerCommand::AddRepo {
                repo_id: repo_name,
                repo_url: req.url.clone(),
                poll_override: None,
                branch: req.branch.clone(),
            })
            .await;
    }

    // Update webhook allowed repos so pushes are accepted immediately.
    let canonical = nestweaver_engine::jobs::canonical_repo_id(&req.url);
    if let Some(ref lock) = state.webhook_allowed_repos
        && let Ok(mut guard) = lock.write()
        && let Some(ref mut set) = *guard
    {
        set.insert(canonical.clone());
    }

    // Webhook jobs are enqueued with the configured URL (nw-909).
    if let Some(ref lock) = state.webhook_repo_urls
        && let Ok(mut guard) = lock.write()
    {
        guard.insert(canonical.clone(), req.url.clone());
    }

    // Update webhook branch map if a branch was specified.
    if let Some(ref branch) = req.branch
        && let Some(ref lock) = state.webhook_repo_branches
        && let Ok(mut guard) = lock.write()
    {
        guard.insert(canonical, branch.clone());
    }

    Ok(Json(MessageResponse {
        message: format!("repo {} queued for indexing", req.url),
    }))
}

fn run_admin_remove_repo_with<C, D>(
    store: &nestweaver_store::GraphStore,
    db_path: &std::path::Path,
    repo_uid: &str,
    clear_derived: C,
    delete_repo: D,
) -> Result<(), (StatusCode, String)>
where
    C: FnOnce(&nestweaver_store::GraphStore, &str) -> Result<(), (StatusCode, String)>,
    D: FnOnce(&nestweaver_store::GraphStore, &str) -> Result<(), (StatusCode, String)>,
{
    store
        .bulk_delete_repo_files_and_symbols(repo_uid)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("bulk_delete failed: {e}"),
            )
        })?;
    let cascade_result = clear_derived(store, repo_uid).and_then(|()| delete_repo(store, repo_uid));
    let reconciliation = nestweaver_engine::finalize_code_graph_deletion(
        store,
        db_path,
        &[repo_uid.to_string()],
        "admin repo removal",
    );
    match (cascade_result, reconciliation) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(mutation), Ok(())) => Err(mutation),
        (Ok(()), Err(reconciliation)) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            reconciliation.to_string(),
        )),
        (Err((status, mutation)), Err(reconciliation)) => {
            Err((status, format!("{mutation}; {reconciliation}")))
        }
    }
}

/// DELETE /admin/api/repos/:id — remove a repo.
pub async fn remove_repo(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
    Path(repo_uid): Path<String>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    // Admission must precede queue/config/scheduler as well as graph mutation:
    // all are durable parts of this operation and none may outlive shutdown.
    // The task owns the admission (and the entire mutation) independently of
    // the HTTP request future: dropping an axum request drops its JoinHandle,
    // not the spawned task, so a disconnected/aborted client cannot make the
    // drain counter reach zero while spawn_blocking still owns graph work.
    run_owned_admin_mutation(state, move |state| remove_repo_owned(state, repo_uid)).await
}

/// A repo resolved for removal: its URL, and its graph uid when it has been
/// indexed (`None` for a repo that never produced a graph node).
struct RemovalTarget {
    url: String,
    graph_uid: Option<String>,
}

fn internal<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> (StatusCode, String) + '_ {
    move |e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{what}: {e}"))
}

/// Resolve `{id}` of `DELETE /admin/api/repos/{id}` to ONE repo (nw-878).
///
/// `id` is the graph uid, or — for any repo, indexed or not — its canonical
/// URL (what the job queue and the dead-letter listing report), config
/// name, or the effective name shown for an indexed repo. An id naming more
/// than one distinct repo (duplicate name, or a name equal to another repo's
/// URL) is a 409 listing the candidates rather than a guess. Store,
/// config and queue errors are 500s: only a clean "no such repo anywhere" is
/// 404.
fn resolve_removal_target(
    state: &AdminState,
    id: &str,
) -> Result<RemovalTarget, (StatusCode, String)> {
    let graph_repos = state
        .daemon_store
        .list_repos(None)
        .map_err(internal("list repos"))?;

    if let Some(repo) = graph_repos.iter().find(|r| r.uid == id) {
        return Ok(RemovalTarget {
            url: repo.url.clone(),
            graph_uid: Some(repo.uid.clone()),
        });
    }

    let canonical = nestweaver_engine::jobs::canonical_repo_id(id);
    let config_repos = match &state.config_path {
        Some(path) => {
            nestweaver_engine::InstanceConfig::from_file(path)
                .map_err(internal("read config"))?
                .repos
        }
        None => Vec::new(),
    };

    // Candidate URLs keyed by canonical id (first spelling wins; config first).
    let mut by_url: std::collections::BTreeMap<String, String> = Default::default();
    fn remember(by_url: &mut std::collections::BTreeMap<String, String>, url: &str) {
        by_url
            .entry(nestweaver_engine::jobs::canonical_repo_id(url))
            .or_insert_with(|| url.to_string());
    }
    // Pass 1: the id is a URL.
    for r in &config_repos {
        if nestweaver_engine::jobs::canonical_repo_id(&r.url) == canonical {
            remember(&mut by_url, &r.url);
        }
    }
    for r in &graph_repos {
        if nestweaver_engine::jobs::canonical_repo_id(&r.url) == canonical {
            remember(&mut by_url, &r.url);
        }
    }
    {
        let queue = acquire_job_queue(&state.job_queue, &state.db_path)
            .map_err(internal("open job queue"))?;
        for key in [canonical.as_str(), id] {
            if let Some(job) = queue.job_for_repo(key).map_err(internal("look up job"))?
                // A cancelled row is a repo that was already removed.
                && job.status != nestweaver_engine::jobs::JobStatus::Cancelled
            {
                remember(&mut by_url, &job.repo_url);
            }
        }
    }
    // The id is a configured or displayed name. A name that also matches a
    // different repo's URL (or another repo's name) is ambiguous, not shadowed.
    for r in &config_repos {
        if r.name.as_deref() == Some(id) {
            remember(&mut by_url, &r.url);
        }
    }
    for r in &graph_repos {
        if effective_admin_repo_name(r) == id {
            remember(&mut by_url, &r.url);
        }
    }

    let mut urls = by_url.into_values();
    let Some(url) = urls.next() else {
        return Err((StatusCode::NOT_FOUND, format!("repo {id} not found")));
    };
    let rest: Vec<String> = urls.collect();
    if !rest.is_empty() {
        let mut all = vec![url];
        all.extend(rest);
        return Err((
            StatusCode::CONFLICT,
            format!(
                "repo id {id} is ambiguous; delete by an exact UID or unambiguous URL: {}",
                all.join(", ")
            ),
        ));
    }
    let want = nestweaver_engine::jobs::canonical_repo_id(&url);
    let graph_uid = graph_repos
        .iter()
        .find(|r| nestweaver_engine::jobs::canonical_repo_id(&r.url) == want)
        .map(|r| r.uid.clone());
    Ok(RemovalTarget { url, graph_uid })
}

async fn remove_repo_owned(
    state: Arc<AdminState>,
    repo_uid: String,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let store = state.daemon_store.clone();
    let _mutation_gate = match &state.write_gate {
        Some(gate) => Some(gate.lock("admin_remove_repo").await),
        None => None,
    };

    // Resolve the target repo (graph uid, name, or URL) before any mutation so
    // scheduler/webhook cleanup knows its URL, and an unknown id is a 404
    // rather than a silent "removed". One routine serves every id form: the
    // job cancel, config removal and graph deletion below always run for the
    // resolved repo.
    let target = {
        let state = Arc::clone(&state);
        let id = repo_uid.clone();
        tokio::task::spawn_blocking(move || resolve_removal_target(&state, &id))
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("task panicked: {e}"),
                )
            })??
    };
    let repo_url: Option<String> = Some(target.url.clone());
    let graph_uid = target.graph_uid.clone();

    // Purge queued jobs FIRST so no new workers can claim while we delete.
    if let Some(ref url) = repo_url {
        let canonical = nestweaver_engine::jobs::canonical_repo_id(url);
        let job_queue = state.job_queue.clone();
        let db_path = state.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let queue = acquire_job_queue(&job_queue, &db_path)
                .map_err(internal("open job queue for removal"))?;
            queue
                .cancel_repo(&canonical)
                .map_err(internal("cancel repo jobs"))?;
            Ok::<_, (StatusCode, String)>(())
        })
        .await
        .map_err(internal("repo cancellation task failed"))??;
    }

    // Persist the removal before deleting graph data so a failed config write
    // cannot leave the next restart re-admitting the repo silently.
    if let (Some(config_path), Some(url)) = (state.config_path.clone(), repo_url.clone()) {
        tokio::task::spawn_blocking(move || {
            nestweaver_engine::remove_repo_from_config_file(&config_path, &url)
        })
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("task panicked: {e}"),
            )
        })?
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("persist repo removal: {e}"),
            )
        })?;
    }

    state
        .runtime_repo_configs
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&nestweaver_engine::jobs::canonical_repo_id(&target.url));

    // Delete graph data under write mutex. An already-claimed worker will
    // also acquire this mutex before indexing; when it runs, it checks
    // whether the repo node still exists and skips if deleted.
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || {
        // A repo that never produced a graph node has nothing to delete.
        let Some(uid) = graph_uid else {
            return Ok(());
        };
        run_admin_remove_repo_with(
            &store,
            &db_path,
            &uid,
            |store, uid| {
                store.clear_repo_derived_nodes(uid).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("clear_derived failed: {e}"),
                    )
                })
            },
            |store, uid| {
                store.delete_repo_node(uid).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("delete_repo_node failed: {e}"),
                    )
                })
            },
        )
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    // Remove by canonical repository URL, not its non-unique display name.
    if let Some(ref tx) = state.scheduler_tx {
        let _ = tx
            .send(nestweaver_engine::scheduler::SchedulerCommand::RemoveRepo {
                repo_url: target.url.clone(),
            })
            .await;
    }

    // Remove from webhook allowed repos.
    if let Some(ref url) = repo_url {
        let canonical = nestweaver_engine::jobs::canonical_repo_id(url);
        if let Some(ref lock) = state.webhook_allowed_repos
            && let Ok(mut guard) = lock.write()
            && let Some(ref mut set) = *guard
        {
            set.remove(&canonical);
        }
        if let Some(ref lock) = state.webhook_repo_branches
            && let Ok(mut guard) = lock.write()
        {
            guard.remove(&canonical);
        }
        if let Some(ref lock) = state.webhook_repo_urls
            && let Ok(mut guard) = lock.write()
        {
            guard.remove(&canonical);
        }
    }

    Ok(Json(MessageResponse {
        message: format!("repo {} removed", repo_uid),
    }))
}

/// POST /admin/api/repos/:id/reindex — trigger an immediate re-index.
pub async fn trigger_reindex(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
    Path(repo_uid): Path<String>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    run_owned_admin_mutation(state, move |state| trigger_reindex_owned(state, repo_uid)).await
}

async fn trigger_reindex_owned(
    state: Arc<AdminState>,
    repo_uid: String,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let store = state.daemon_store.clone();
    let job_queue = state.job_queue.clone();
    let db_path = state.db_path.clone();
    let uid = repo_uid.clone();
    let branch_map = state.webhook_repo_branches.clone();

    tokio::task::spawn_blocking(move || {
        // Look up the repo URL from the store.
        let repo = store
            .lookup_repo(&uid)
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("lookup repo: {e}"),
                )
            })?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("repo {} not found", uid)))?;

        let queue = acquire_job_queue(&job_queue, &db_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("open job queue: {e}"),
            )
        })?;
        let repo_id = nestweaver_engine::jobs::canonical_repo_id(&repo.url);
        let branch = configured_branch_for_repo(&branch_map, &repo_id);
        queue
            .upsert(
                &repo_id,
                &repo.url,
                nestweaver_engine::jobs::JobTrigger::Webhook,
                branch.as_deref(),
            )
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("enqueue job: {e}"),
                )
            })?;
        Ok::<_, (StatusCode, String)>(())
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    Ok(Json(MessageResponse {
        message: format!("reindex queued for repo {}", repo_uid),
    }))
}

fn configured_branch_for_repo(
    branch_map: &Option<Arc<std::sync::RwLock<std::collections::HashMap<String, String>>>>,
    repo_id: &str,
) -> Option<String> {
    branch_map.as_ref().and_then(|branches| {
        branches
            .read()
            .ok()
            .and_then(|map| map.get(repo_id).cloned())
    })
}

// ── Queue management ───────────────────────────────────────────────────

async fn admin_queue_snapshot(
    state: &AdminState,
) -> Result<(QueueDepth, Vec<RunningJobInfo>), (StatusCode, String)> {
    let db_path = state.db_path.clone();
    let job_queue = state.job_queue.clone();
    let result = tokio::task::spawn_blocking(move || {
        let handle = acquire_job_queue(&job_queue, &db_path)?;
        handle.queue_snapshot().map_err(anyhow::Error::from)
    })
    .await;
    match result {
        Ok(Ok(snapshot)) => Ok(snapshot),
        failure => {
            tracing::warn!(error = ?failure, "admin index job queue unavailable");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "index job queue is unavailable".to_string(),
            ))
        }
    }
}

/// GET /admin/api/queue — queue state.
pub async fn get_queue(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Result<Json<QueueInfo>, (StatusCode, String)> {
    let (depth, running) = admin_queue_snapshot(&state).await?;
    Ok(Json(QueueInfo {
        depth: depth.active_count(),
        drained: state.drained.load(Ordering::Relaxed),
        pending: Some(depth.pending),
        by_priority: None,
        running: Some(running),
    }))
}

// ── Drain/Resume ───────────────────────────────────────────────────────

/// POST /admin/api/drain — stop workers from picking new jobs.
pub async fn drain(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Json<MessageResponse> {
    state.drained.store(true, Ordering::SeqCst);
    tracing::info!("admin API: workers drained");
    Json(MessageResponse {
        message: "workers drained — in-flight jobs will finish, no new jobs picked".to_string(),
    })
}

/// POST /admin/api/resume — resume normal processing.
///
/// nw-881: refused with 503 once shutdown has started, like every other admin
/// mutation. `begin_shutdown_drain` sets `drained` to stop new claims; an
/// un-drain here would let the worker claim and run queued jobs inside the
/// drain and extend it indefinitely.
pub async fn resume(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    const REFUSAL: &str = "daemon is shutting down and is not resuming workers; \
                           retry against the daemon that starts next";
    if state.shutdown_started.load(Ordering::SeqCst) {
        return Err((StatusCode::SERVICE_UNAVAILABLE, REFUSAL.to_string()));
    }
    state.drained.store(false, Ordering::SeqCst);
    // Shutdown can begin between the check and the store; its `drained = true`
    // would then be overwritten. Re-assert it (the worker also gates on
    // `shutdown_started`, so this is belt and braces).
    if state.shutdown_started.load(Ordering::SeqCst) {
        state.drained.store(true, Ordering::SeqCst);
        return Err((StatusCode::SERVICE_UNAVAILABLE, REFUSAL.to_string()));
    }
    tracing::info!("admin API: workers resumed");
    Ok(Json(MessageResponse {
        message: "workers resumed".to_string(),
    }))
}

/// GET /admin/api/drain/status — current drain state.
pub async fn drain_status(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Json<DrainStatus> {
    Json(DrainStatus {
        drained: state.drained.load(Ordering::Relaxed),
        active_reads: state.active_reads.load(Ordering::Relaxed),
        active_writes: state.active_writes.load(Ordering::Relaxed),
    })
}

// ── Dead letter ────────────────────────────────────────────────────────

/// GET /admin/api/dead-letter — list dead-letter entries.
pub async fn list_dead_letter(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let job_queue = state.job_queue.clone();
    let db_path = state.db_path.clone();

    let entries = tokio::task::spawn_blocking(move || {
        let queue = acquire_job_queue(&job_queue, &db_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("open job queue: {e}"),
            )
        })?;
        let dead = queue.dead_letters().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("dead_letters: {e}"),
            )
        })?;
        let values: Vec<serde_json::Value> = dead
            .into_iter()
            .map(|j| {
                serde_json::json!({
                    "id": j.id,
                    "repo_id": j.repo_id,
                    "repo_url": j.repo_url,
                    // Frontend-expected fields:
                    "repo": j.repo_id,
                    "error": j.error_msg,
                    "last_attempt": j.updated_at,
                    "attempts": j.attempt,
                    // Keep original fields for backwards compat:
                    "attempt": j.attempt,
                    "max_attempts": j.max_attempts,
                    "updated_at": j.updated_at,
                })
            })
            .collect();
        Ok::<_, (StatusCode, String)>(values)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    Ok(Json(entries))
}

/// POST /admin/api/dead-letter/:id/retry — retry a dead-letter entry.
///
/// The `:id` parameter is the integer primary key from the dead-letter listing,
/// not the `repo_id` string. This matches the `id` field in the JSON returned
/// by `GET /admin/api/dead-letter`.
pub async fn retry_dead_letter(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    run_owned_admin_mutation(state, move |state| retry_dead_letter_owned(state, id)).await
}

async fn retry_dead_letter_owned(
    state: Arc<AdminState>,
    id: String,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let job_queue = state.job_queue.clone();
    let db_path = state.db_path.clone();
    let job_id: i64 = id
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, format!("invalid job id: {id}")))?;

    let retried = tokio::task::spawn_blocking(move || {
        let queue = acquire_job_queue(&job_queue, &db_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("open job queue: {e}"),
            )
        })?;
        queue.reset_dead_letter_by_id(job_id).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reset_dead_letter: {e}"),
            )
        })
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    if retried {
        Ok(Json(MessageResponse {
            message: format!("dead-letter entry {} queued for retry", id),
        }))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            format!("no dead-letter entry with id {id}"),
        ))
    }
}

/// DELETE /admin/api/dead-letter/:id — dismiss a dead-letter entry.
pub async fn dismiss_dead_letter(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    run_owned_admin_mutation(state, move |state| dismiss_dead_letter_owned(state, id)).await
}

async fn dismiss_dead_letter_owned(
    state: Arc<AdminState>,
    id: String,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let job_queue = state.job_queue.clone();
    let db_path = state.db_path.clone();
    let job_id: i64 = id
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, format!("invalid job id: {id}")))?;

    let dismissed = tokio::task::spawn_blocking(move || {
        let queue = acquire_job_queue(&job_queue, &db_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("open job queue: {e}"),
            )
        })?;
        queue.dismiss_dead_letter(job_id).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("dismiss_dead_letter: {e}"),
            )
        })
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    if dismissed {
        Ok(Json(MessageResponse {
            message: format!("dead-letter entry {} dismissed", id),
        }))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            format!("no dead-letter entry with id {id}"),
        ))
    }
}

// ── Config reload ──────────────────────────────────────────────────────

/// POST /admin/api/reload — hot-reload instance.toml.
pub async fn reload_config(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    run_owned_admin_mutation(state, reload_config_owned).await
}

async fn reload_config_owned(
    state: Arc<AdminState>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let Some(ref config_path) = state.config_path else {
        return Ok(Json(MessageResponse {
            message: "no config path configured — daemon started without --config".to_string(),
        }));
    };

    let path = config_path.clone();
    let store = state.daemon_store.clone();
    let db_path = state.db_path.clone();
    let job_queue = state.job_queue.clone();
    let runtime_repos = state.runtime_repo_configs.clone();
    let enqueue_debt = state.reload_enqueue_debt.clone();
    let runtime_retrieval_weights = state.runtime_retrieval_weights.clone();
    let startup_authz = state.startup_authz.clone();
    let write_gate = state.write_gate.clone();
    let (message, reloaded_cfg) = tokio::task::spawn_blocking(move || {
        let _guard = write_gate.as_ref().map(|gate| gate.blocking_lock("config_reload"));
        match nestweaver_engine::InstanceConfig::from_file_validated(&path) {
            Ok((cfg, warnings)) => {
                if cfg.authz.as_ref().unwrap_or(&Default::default()) != &startup_authz {
                    let message = "authorization changes require a daemon restart; reload was not applied";
                    tracing::warn!(%message, "configuration reload retained the daemon's startup authorization policy");
                    return Err((StatusCode::CONFLICT, message.to_string()));
                }
                for warning in &warnings {
                    tracing::warn!(
                        path = %path.display(),
                        %warning,
                        "config reload: config validate rejects this; applied anyway"
                    );
                }
                let next_runtime = nestweaver_engine::worker::runtime_repo_configs(&cfg);
                let previous_runtime = std::mem::replace(
                    &mut *runtime_repos.write().unwrap_or_else(|e| e.into_inner()),
                    next_runtime.clone(),
                );
                let repo_count = cfg.repos.len();
                tracing::info!(
                    path = %path.display(),
                    repos = repo_count,
                    "config reloaded from disk"
                );

                // ── Reconcile declared repos vs indexed repos ─────────
                let queue = match acquire_job_queue(&job_queue, &db_path) {
                    Ok(queue) => Some(queue),
                    Err(error) => {
                        tracing::warn!(%error, "config reload: job queue could not be opened");
                        None
                    }
                };

                // Compare by canonical id (not raw URL) so `.git` / trailing
                // slash spellings of one repo are the same repo.
                let declared_ids: std::collections::HashSet<String> = cfg
                    .repos
                    .iter()
                    .map(|r| nestweaver_engine::jobs::canonical_repo_id(&r.url))
                    .collect();

                // Collect indexed repo URLs from the store.
                let indexed_urls: Vec<String> = store
                    .list_repos(None)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| r.url)
                    .collect();
                let indexed_ids: std::collections::HashSet<String> = indexed_urls
                    .iter()
                    .map(|u| nestweaver_engine::jobs::canonical_repo_id(u))
                    .collect();

                // nw-932: the settings swap above is not retried by an
                // identical reload (previous == next), so a repo whose enqueue
                // failed stays owed until an enqueue succeeds. Repos no longer
                // declared owe nothing.
                let mut debt = enqueue_debt.lock().unwrap_or_else(|e| e.into_inner());
                debt.retain(|id| declared_ids.contains(id));

                let mut new_repos = 0usize;
                let mut not_queued_repos = 0usize;
                let mut orphaned_repos = 0usize;
                let mut skipped_repos = 0usize;
                let mut dead_lettered_repos = 0usize;
                let mut branch_changed_repos = 0usize;
                let mut cancelled_jobs = 0usize;

                // nw-912: the config is the declared set. Jobs still pending/
                // running for a repo that is no longer declared must stop, or a
                // removed repo keeps cloning, indexing and committing.
                if let Some(ref q) = queue {
                    match q.cancel_repos_not_in(&declared_ids) {
                        Ok(cancelled) => {
                            for repo_id in &cancelled {
                                tracing::warn!(
                                    repo = %repo_id,
                                    "config reload: cancelled job for repo no longer in config"
                                );
                            }
                            cancelled_jobs = cancelled.len();
                        }
                        Err(e) => tracing::error!(
                            error = %e,
                            "config reload: failed to cancel jobs for removed repos"
                        ),
                    }
                }

                for r in &cfg.repos {
                    let repo_id = nestweaver_engine::jobs::canonical_repo_id(&r.url);
                    let existing = queue
                        .as_ref()
                        .and_then(|q| q.job_for_repo(&repo_id).ok().flatten());
                    let quarantined = existing
                        .as_ref()
                        .is_some_and(|j| j.status == nestweaver_engine::jobs::JobStatus::DeadLetter);
                    // nw-913: a changed `branch` must take effect. The job row
                    // holds the last configured branch, including the default
                    // branch represented by None.
                    let branch_changed = existing.as_ref().is_some_and(|j| j.branch != r.branch);
                    let settings_changed = previous_runtime.get(&repo_id)
                        != next_runtime.get(&repo_id)
                        || debt.contains(&repo_id);
                    let is_new = !indexed_ids.contains(&repo_id);

                    if !quarantined && !is_new && !branch_changed && !settings_changed {
                        continue;
                    }

                    // Config-sourced repos bypass the add_repo API and its
                    // SSRF validation, so re-run the same synchronous URL
                    // checks here and refuse to enqueue any internal/private
                    // target declared in config. DNS resolution is skipped
                    // (reload must stay non-blocking); literal/encoded
                    // internal IPs and localhost/metadata hosts are still
                    // rejected.
                    if !quarantined && !config_repo_url_allowed(&r.url) {
                        tracing::warn!(
                            url = %r.url,
                            "config reload: skipping repo — URL rejected by SSRF guard"
                        );
                        skipped_repos += 1;
                        // A refused repo owes no enqueue.
                        debt.remove(&repo_id);
                        continue;
                    }
                    let trigger = if is_new {
                        nestweaver_engine::jobs::JobTrigger::Unindexed
                    } else {
                        nestweaver_engine::jobs::JobTrigger::Webhook
                    };
                    // Shared with startup: a dead-lettered repo stays
                    // quarantined (only the explicit dead-letter retry resets
                    // it); a corrected branch is still recorded for that retry.
                    // nw-924: distinguish "left quarantined" (Ok(false)) from
                    // "the queue was unavailable or the upsert failed" (Err /
                    // no queue). The summary below must never claim a repo was
                    // queued when it was not.
                    let enqueue_failed;
                    let enqueued = match queue.as_ref() {
                        Some(q) => {
                            if branch_changed && r.branch.is_none() && !quarantined {
                                let _ = q.clear_branch(&repo_id);
                            }
                            match q.enqueue_declared_repo(
                                &repo_id,
                                &r.url,
                                trigger,
                                r.branch.as_deref(),
                            ) {
                                Ok(enqueued) => {
                                    enqueue_failed = false;
                                    debt.remove(&repo_id);
                                    enqueued
                                }
                                Err(error) => {
                                    tracing::warn!(url = %r.url, %error, "config reload: could not enqueue repo");
                                    enqueue_failed = true;
                                    false
                                }
                            }
                        }
                        None => {
                            enqueue_failed = true;
                            false
                        }
                    };
                    if enqueue_failed {
                        debt.insert(repo_id.clone());
                    }
                    if quarantined {
                        tracing::warn!(
                            url = %r.url,
                            "config reload: repo is dead-lettered — not re-queued (retry it explicitly)"
                        );
                        dead_lettered_repos += 1;
                    } else if enqueue_failed {
                        tracing::warn!(url = %r.url, "config reload: repo NOT queued — job queue unavailable");
                        not_queued_repos += 1;
                    } else if is_new {
                        tracing::info!(url = %r.url, "config reload: new repo — queueing for indexing");
                        new_repos += 1;
                    } else if enqueued {
                        tracing::info!(
                            url = %r.url,
                            branch = ?r.branch,
                            "config reload: branch or settings changed — re-queueing for indexing"
                        );
                        branch_changed_repos += 1;
                    }
                }

                // Indexed repos no longer in config: log warning.
                for url in &indexed_urls {
                    if !declared_ids.contains(&nestweaver_engine::jobs::canonical_repo_id(url)) {
                        tracing::warn!(
                            url = %url,
                            "config reload: repo no longer in config (orphaned)"
                        );
                        orphaned_repos += 1;
                    }
                }

                let mut msg = format!(
                    "config reloaded from {} ({} repos configured)",
                    path.display(),
                    repo_count,
                );
                if new_repos > 0 {
                    msg.push_str(&format!(", {} new repos queued", new_repos));
                }
                if not_queued_repos > 0 {
                    msg.push_str(&format!(
                        ", {} repos could NOT be queued (job queue unavailable or enqueue failed; see the daemon log)",
                        not_queued_repos
                    ));
                }
                if orphaned_repos > 0 {
                    msg.push_str(&format!(", {} orphaned repos", orphaned_repos));
                }
                if skipped_repos > 0 {
                    msg.push_str(&format!(
                        ", {} repos skipped (rejected URL)",
                        skipped_repos
                    ));
                }
                if branch_changed_repos > 0 {
                    msg.push_str(&format!(
                        ", {} repos re-queued (branch or settings changed)",
                        branch_changed_repos
                    ));
                }
                if dead_lettered_repos > 0 {
                    msg.push_str(&format!(
                        ", {} dead-lettered repos left quarantined (retry explicitly)",
                        dead_lettered_repos
                    ));
                }
                if cancelled_jobs > 0 {
                    msg.push_str(&format!(
                        ", {} jobs cancelled (repo removed from config)",
                        cancelled_jobs
                    ));
                }
                *runtime_retrieval_weights.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some([
                    cfg.embedding.weight_ppr,
                    cfg.embedding.weight_bm25,
                    cfg.embedding.weight_semantic,
                ]);
                Ok((msg, cfg))
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "config reload failed");
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to parse config: {e}"),
                ))
            }
        }
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task panicked: {e}"),
        )
    })??;

    // Notify the live scheduler so it picks up added/removed repos
    // without a daemon restart.
    if let Some(ref tx) = state.scheduler_tx {
        let cfg = &reloaded_cfg;
        let repos: Vec<_> = cfg
            .repos
            .iter()
            .map(|r| {
                let repo_name = r
                    .name
                    .clone()
                    .unwrap_or_else(|| nestweaver_engine::pull::repo_name_from_url(&r.url));
                let poll_override = r
                    .poll
                    .as_deref()
                    .and_then(|p| nestweaver_engine::config::parse_poll_override(p).ok());
                (repo_name, r.url.clone(), poll_override, r.branch.clone())
            })
            .collect();
        let new_min_poll = nestweaver_engine::config::parse_duration(&cfg.server.indexing.min_poll);
        let new_max_poll = nestweaver_engine::config::parse_duration(&cfg.server.indexing.max_poll);
        let _ = tx
            .send(
                nestweaver_engine::scheduler::SchedulerCommand::ReloadConfig {
                    repos,
                    min_poll: new_min_poll,
                    max_poll: new_max_poll,
                },
            )
            .await;
    }

    // Update webhook state so new/changed repos take effect without restart.
    {
        let cfg = &reloaded_cfg;
        if let Some(ref lock) = state.webhook_allowed_repos {
            let new_allowed: std::collections::HashSet<String> = cfg
                .repos
                .iter()
                .filter(|r| r.poll.as_deref() != Some("manual"))
                .map(|r| nestweaver_engine::jobs::canonical_repo_id(&r.url))
                .collect();
            if let Ok(mut guard) = lock.write() {
                *guard = Some(new_allowed);
            }
        }
        if let Some(ref lock) = state.webhook_repo_urls {
            let new_urls: std::collections::HashMap<String, String> = cfg
                .repos
                .iter()
                .map(|r| {
                    (
                        nestweaver_engine::jobs::canonical_repo_id(&r.url),
                        r.url.clone(),
                    )
                })
                .collect();
            if let Ok(mut guard) = lock.write() {
                *guard = new_urls;
            }
        }
        if let Some(ref lock) = state.webhook_repo_branches {
            let new_branches: std::collections::HashMap<String, String> = cfg
                .repos
                .iter()
                .filter_map(|r| {
                    r.branch.as_ref().map(|b| {
                        (
                            nestweaver_engine::jobs::canonical_repo_id(&r.url),
                            b.clone(),
                        )
                    })
                })
                .collect();
            if let Ok(mut guard) = lock.write() {
                *guard = new_branches;
            }
        }
    }

    Ok(Json(MessageResponse { message }))
}

// ── Status ─────────────────────────────────────────────────────────────

/// GET /admin/api/status — full server status.
pub async fn get_status(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
) -> Result<Json<AdminStatus>, (StatusCode, String)> {
    let store = state.daemon_store.clone();
    let repo_state = tokio::task::spawn_blocking(move || {
        let repos = store.list_repos(None)?;
        let indexed = repos.iter().filter(|repo| !repo.indexed_sha.is_empty());
        let indexed_count = indexed.clone().count();
        let stale_count = indexed
            .filter(|repo| repo.staleness_commits_behind > 0)
            .count();
        Ok::<_, nestweaver_store::StoreError>((
            repos.len(),
            indexed_count,
            stale_count,
            store.count_symbols()?,
        ))
    });
    let (queue, repo_state) = tokio::join!(admin_queue_snapshot(&state), repo_state);
    let (depth, _) = queue?;
    let (repo_count, indexed_count, stale_count, symbol_count) = repo_state
        .map_err(internal("read server status task"))?
        .map_err(internal("read server status"))?;
    let writer_operation = state
        .write_gate
        .as_ref()
        .and_then(|gate| gate.holder_snapshot())
        .map(|(operation, _)| operation);

    let db_size_bytes = std::fs::metadata(&state.db_path)
        .map(|m| m.len())
        .unwrap_or(0);

    Ok(Json(AdminStatus {
        instance_id: state.instance_id.clone(),
        uptime_seconds: state.start_time.elapsed().as_secs(),
        server_mode: true,
        repo_count,
        active_reads: state.active_reads.load(Ordering::Relaxed),
        active_writes: state.active_writes.load(Ordering::Relaxed),
        queue_depth: depth.active_count(),
        drained: state.drained.load(Ordering::Relaxed),
        version: env!("CARGO_PKG_VERSION").to_string(),
        db_size_bytes,
        writer_operation,
        repos: RepoStats {
            total: repo_count,
            indexed: indexed_count,
            stale: stale_count,
            dead_letter: depth.dead_letter as usize,
        },
        symbols: SymbolStats {
            total: symbol_count,
        },
        queue: QueueStats {
            pending: u32::try_from(depth.pending).unwrap_or(u32::MAX),
            running: u32::try_from(depth.running).unwrap_or(u32::MAX),
            dead_letter: depth.dead_letter as usize,
        },
        connections: Connections {
            grpc: state.active_reads.load(Ordering::Relaxed)
                + state.active_writes.load(Ordering::Relaxed),
            mcp: state.mcp_sessions.load(Ordering::Relaxed),
        },
    }))
}

// ── Device-flow authentication (OAuth 2.0 Device Grant, RFC 8628) ──────

/// How long a device grant stays valid before it must be re-requested.
const DEVICE_CODE_TTL_SECS: u64 = 600;
/// Minimum interval (seconds) the client should wait between token polls.
const DEVICE_POLL_INTERVAL_SECS: u64 = 5;
/// Unambiguous alphabet for user codes — omits easily confused characters
/// (0/O, 1/I/L) so codes are easy to read aloud and type.
const USER_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// Per-IP request budget (per minute) for the unauthenticated `/auth/device`
/// and `/auth/token` endpoints. A legitimate device-flow client polls `/token`
/// every `DEVICE_POLL_INTERVAL_SECS` (~12/min), so this leaves ample headroom
/// while throttling floods.
pub const AUTH_RATE_PER_MIN: u64 = 60;
/// Upper bound on the number of distinct client keys the auth rate limiter
/// tracks. Prevents the limiter map from becoming its own unbounded-growth DoS
/// when an attacker rotates source IPs.
pub const AUTH_RATE_MAX_KEYS: usize = 4096;
/// Max request body accepted on the `/auth` router. Device-flow bodies are a
/// tiny JSON object (`device_code`/`user_code`); 4 KiB is generous.
pub const AUTH_BODY_LIMIT_BYTES: usize = 4096;

/// The bounded limiter and its peer key moved to `nestweaver_schema` so the
/// MCP, admin, metrics and gRPC listeners share one failed-authentication
/// limiter (nw-oy9s).
pub use nestweaver_schema::http_auth::AuthRateLimiter;
use nestweaver_schema::http_auth::auth_peer_key;

#[derive(Clone)]
pub struct AuthAdmissionKey(String);

/// Derive the rate-limit key for an inbound `/auth` request.
///
/// Prefers the direct peer address (`ConnectInfo`, unspoofable). The daemon
/// supplies it on both the plaintext listener and the daemon-terminated TLS
/// listener, so in server mode the key is always the direct TCP peer IP and
/// forwarded-for headers never choose the bucket. Only when a caller mounts this
/// router without peer info (embedders, unit tests) does it fall back to
/// `X-Forwarded-For`/`X-Real-IP`, which a client can forge; if neither is
/// present the key collapses to a single global bucket.
fn auth_rate_limit_key(req: &axum::extract::Request) -> String {
    if let Some(ci) = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        return auth_peer_key(ci.0.ip());
    }
    if let Some(ip) = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("xff:{ip}");
    }
    if let Some(ip) = req
        .headers()
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("xrip:{ip}");
    }
    "global".to_string()
}

/// Axum middleware enforcing [`AuthRateLimiter`] on the public device-flow
/// endpoints. On rejection, the token endpoint returns the RFC 8628 `slow_down`
/// error (so polling clients back off); other endpoints get a plain 429.
pub async fn auth_rate_limit(
    limiter: Arc<AuthRateLimiter>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let key = auth_rate_limit_key(&req);
    if !limiter.check(&key) {
        if req.uri().path().ends_with("/token") {
            // RFC 8628 §3.5: tell polling clients to slow down.
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(DeviceErrorResponse {
                    error: "slow_down".to_string(),
                }),
            )
                .into_response();
        }
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "rate limit exceeded; slow down".to_string(),
        )
            .into_response();
    }
    req.extensions_mut().insert(AuthAdmissionKey(key));
    next.run(req).await
}

#[derive(Serialize)]
pub struct DeviceAuthResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Deserialize)]
pub struct DeviceTokenRequest {
    pub device_code: String,
}

#[derive(Serialize)]
pub struct DeviceTokenResponse {
    pub access_token: String,
}

#[derive(Serialize)]
pub struct DeviceErrorResponse {
    pub error: String,
}

#[derive(Deserialize)]
pub struct DeviceApproveRequest {
    pub user_code: String,
}

/// Number of characters in a generated user code.
const USER_CODE_LEN: usize = 8;
/// Hard cap on concurrently-pending device grants. The map is also TTL-pruned,
/// but the cap bounds memory against an unauthenticated flood on `/auth/device`
/// (the endpoint is public, so without this it could grow without bound).
const MAX_PENDING_DEVICES: usize = 1024;
const MAX_PENDING_PER_CLIENT: usize = 16;
/// Bound on how many times we re-roll a colliding `user_code` before giving up.
/// With a 30^8 space and ≤1024 pending grants, a single roll almost never
/// collides; the cap just guarantees termination.
const USER_CODE_MAX_ATTEMPTS: usize = 16;

/// Generate a short, human-readable user code (8 chars from an unambiguous
/// uppercase-alnum alphabet). Randomness comes from v4 UUIDs (getrandom-backed)
/// so we don't pull in an extra RNG dependency.
///
/// Bytes are mapped to the alphabet by **rejection sampling**, not `% len`: the
/// alphabet has 30 symbols and 256 is not a multiple of 30, so a plain modulo
/// would bias the first 16 symbols. We discard any byte ≥ the largest multiple
/// of the alphabet length that fits in a `u8` (240), leaving a uniform mapping.
fn generate_user_code() -> String {
    let alpha_len = USER_CODE_ALPHABET.len() as u16; // 30
    // Largest multiple of the alphabet length that fits in a u8 (240). Bytes at
    // or above this are rejected to avoid modulo bias.
    let reject_threshold = (256 / alpha_len * alpha_len) as u8;

    let mut out = String::with_capacity(USER_CODE_LEN);
    while out.len() < USER_CODE_LEN {
        // Pull a fresh batch of CSPRNG bytes; UUID v4 is getrandom-backed.
        for &b in uuid::Uuid::new_v4().into_bytes().iter() {
            if out.len() >= USER_CODE_LEN {
                break;
            }
            if b < reject_threshold {
                out.push(USER_CODE_ALPHABET[(b % alpha_len as u8) as usize] as char);
            }
        }
    }
    out
}

/// Generate a `user_code` that is unique among the currently-pending grants
/// (compared canonically). Returns `None` if a unique code couldn't be found
/// within `USER_CODE_MAX_ATTEMPTS` rolls (practically impossible at our cap).
fn generate_unique_user_code(
    map: &std::collections::HashMap<String, PendingDevice>,
) -> Option<String> {
    let taken: std::collections::HashSet<String> = map
        .values()
        .map(|p| normalize_user_code(&p.user_code))
        .collect();
    for _ in 0..USER_CODE_MAX_ATTEMPTS {
        let code = generate_user_code();
        if !taken.contains(&normalize_user_code(&code)) {
            return Some(code);
        }
    }
    None
}

/// Canonicalize a user code for comparison: uppercase, keep only alphanumerics
/// (so an admin can paste `WDJB-MJHT` or `wdjb mjht` and still match).
fn normalize_user_code(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Drop expired grants so the pending map can't grow without bound.
fn prune_expired(map: &mut std::collections::HashMap<String, PendingDevice>) {
    let now = std::time::Instant::now();
    map.retain(|_, v| v.expires_at > now);
}

/// Build an RFC 8628 token-endpoint error response (`400` + `{ "error": ... }`).
fn device_error(error: &str) -> (StatusCode, Json<DeviceErrorResponse>) {
    (
        StatusCode::BAD_REQUEST,
        Json(DeviceErrorResponse {
            error: error.to_string(),
        }),
    )
}

/// Derive the externally-visible base URL of this server from request headers,
/// honoring a reverse-proxy `X-Forwarded-Proto`. Used to build the verification
/// URIs handed back to the developer.
///
/// nw-884: both header values are attacker-influenceable (the endpoint is
/// unauthenticated and a proxy may forward arbitrary `X-Forwarded-Proto`), and
/// the result is handed to a client that opens it. So the scheme is restricted
/// to `http`/`https` and the host to a plain `host[:port]` authority; anything
/// else falls back to the safe defaults rather than being echoed.
#[cfg(test)]
fn verification_base(
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
    advertised: Option<&str>,
) -> String {
    // HTTP/2 carries the authority in `:authority` (the request URI), not a
    // `host` header; try the header first, then the URI, then the address the
    // daemon itself serves on.
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .and_then(valid_authority)
        .or_else(|| uri.authority().and_then(|a| valid_authority(a.as_str())))
        .or_else(|| advertised.and_then(valid_authority))
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| v == "http" || v == "https")
        .unwrap_or_else(|| "http".to_string());
    format!("{scheme}://{host}")
}

/// A syntactically valid `host[:port]` authority: no userinfo, a DNS name /
/// IPv4 / bracketed IPv6 host, and a numeric port <= 65535 when present.
#[cfg(test)]
fn valid_authority(raw: &str) -> Option<String> {
    let h = raw.trim();
    if h.is_empty()
        || h.len() > 255
        || !h
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return None;
    }
    let authority: axum::http::uri::Authority = h.parse().ok()?;
    let host = authority.host();
    let rest = h.strip_prefix(host)?;
    let host_ok = if let Some(inner) = host.strip_prefix('[') {
        inner
            .strip_suffix(']')
            .is_some_and(|v| v.parse::<std::net::Ipv6Addr>().is_ok())
    } else {
        host.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
            && !host.contains(':')
            && !host.ends_with('-')
    };
    if !host_ok {
        return None;
    }
    if !rest.is_empty() {
        let port = rest.strip_prefix(':')?;
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return None;
        }
    }
    Some(h.to_string())
}

/// POST /auth/device — start a device-authorization grant (no auth).
///
/// Returns a `device_code` (opaque) and a `user_code` (shown to the developer),
/// along with the verification URIs and polling parameters per RFC 8628 §3.2.
pub async fn device_authorize(
    State(state): State<Arc<AdminState>>,
    axum::Extension(AuthAdmissionKey(client_key)): axum::Extension<AuthAdmissionKey>,
) -> Result<Json<DeviceAuthResponse>, (StatusCode, String)> {
    let device_code = uuid::Uuid::new_v4().to_string();

    let expires_at =
        std::time::Instant::now() + std::time::Duration::from_secs(DEVICE_CODE_TTL_SECS);

    let user_code = {
        let mut map = state.device_flow.write().await;
        prune_expired(&mut map);

        let oldest = map
            .iter()
            .filter(|(_, grant)| grant.client_key == client_key)
            .min_by_key(|(_, grant)| grant.expires_at)
            .map(|(code, _)| code.clone());
        let client_count = map
            .values()
            .filter(|grant| grant.client_key == client_key)
            .count();
        if client_count >= MAX_PENDING_PER_CLIENT
            && let Some(code) = oldest
        {
            map.remove(&code);
        }

        // Bound the pending map: the endpoint is unauthenticated, so without a
        // cap a flood could grow it without limit (TTL pruning alone lags). Once
        // pruning can't free a slot, shed load rather than grow.
        if map.len() >= MAX_PENDING_DEVICES {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "device authorization capacity reached; retry later".to_string(),
            ));
        }

        // Pick a code that doesn't collide with another pending grant, so an
        // admin approving a code can never match two devices.
        let Some(code) = generate_unique_user_code(&map) else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "could not allocate a unique user code; retry later".to_string(),
            ));
        };
        map.insert(
            device_code.clone(),
            PendingDevice {
                client_key,
                user_code: code.clone(),
                expires_at,
                approved_token: None,
            },
        );
        code
    };

    // No browser approval page is hosted on this listener. Empty fields tell
    // clients to direct the administrator to the approval API instead.
    let verification_uri = String::new();
    let verification_uri_complete = String::new();

    Ok(Json(DeviceAuthResponse {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in: DEVICE_CODE_TTL_SECS,
        interval: DEVICE_POLL_INTERVAL_SECS,
    }))
}

/// POST /auth/token — exchange a `device_code` for the granted token (no auth).
///
/// RFC 8628 §3.5: unknown/expired → `expired_token`; pending approval →
/// `authorization_pending`; approved → `200 { access_token }` (one-shot).
pub async fn device_token(
    State(state): State<Arc<AdminState>>,
    Json(req): Json<DeviceTokenRequest>,
) -> Result<Json<DeviceTokenResponse>, (StatusCode, Json<DeviceErrorResponse>)> {
    let mut map = state.device_flow.write().await;
    prune_expired(&mut map);

    // After pruning, a missing entry means it was never issued or has expired.
    let Some(entry) = map.get(&req.device_code) else {
        return Err(device_error("expired_token"));
    };

    match entry.approved_token.clone() {
        None => Err(device_error("authorization_pending")),
        Some(token) => {
            // Single use: remove the grant once the token is handed out.
            map.remove(&req.device_code);
            Ok(Json(DeviceTokenResponse {
                access_token: token,
            }))
        }
    }
}

/// POST /auth/device/approve — admin approves a pending grant (admin auth).
///
/// Looks up the pending grant by `user_code` and attaches the configured org
/// query token (org-wide read token per the security model). The developer's
/// next `POST /auth/token` then succeeds.
pub async fn device_approve(
    _auth: AdminAuth,
    State(state): State<Arc<AdminState>>,
    Json(req): Json<DeviceApproveRequest>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    run_owned_admin_mutation(state, move |state| device_approve_owned(state, req)).await
}

async fn device_approve_owned(
    state: Arc<AdminState>,
    req: DeviceApproveRequest,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let wanted = normalize_user_code(&req.user_code);
    if wanted.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "user_code required".to_string()));
    }
    // Refuse to hand out an empty token: when the server has no query token
    // configured, approval would otherwise grant `""`, silently authenticating
    // the developer as the empty (no-auth) principal.
    //
    // 409 Conflict (vs. 503): this is a misconfiguration of the approval target,
    // not a transient outage — retrying without reconfiguring the server's query
    // token will never succeed, so a 4xx is the honest class. Kept as 409 to
    // match the ambiguous-user_code conflict below and the existing test.
    let Some(granted) = state.auth_token.clone().filter(|t| !t.is_empty()) else {
        return Err((
            StatusCode::CONFLICT,
            "server has no query token configured; device flow unavailable".to_string(),
        ));
    };

    let mut map = state.device_flow.write().await;
    prune_expired(&mut map);

    // Collect every grant whose code matches. `user_code`s are generated to be
    // unique among pending grants, so >1 match means an invariant broke; treat
    // it as an error rather than approving an arbitrary device.
    let matched: Vec<String> = map
        .iter()
        .filter(|(_, entry)| normalize_user_code(&entry.user_code) == wanted)
        .map(|(device_code, _)| device_code.clone())
        .collect();

    match matched.as_slice() {
        [] => Err((
            StatusCode::NOT_FOUND,
            "no pending device with that code".to_string(),
        )),
        [device_code] => {
            if let Some(entry) = map.get_mut(device_code) {
                entry.approved_token = Some(granted);
            }
            Ok(Json(MessageResponse {
                message: "device approved".to_string(),
            }))
        }
        _ => Err((
            StatusCode::CONFLICT,
            "ambiguous user_code: multiple pending grants match".to_string(),
        )),
    }
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use axum::{
        Router,
        routing::{delete, get, post},
    };
    use tower::ServiceExt;

    fn test_admin_state() -> Arc<AdminState> {
        admin_state_with_auth(Some("test-query-token".to_string()))
    }

    /// In server mode the admin router is nested in the UI router, and a
    /// nested router without its own fallback inherits the UI's, which says
    /// the admin API is not served here. An unknown admin route must say it
    /// is an unknown admin route instead.
    #[tokio::test]
    async fn an_unknown_admin_route_in_server_mode_is_its_own_json_404() {
        let store = nestweaver_store::GraphStore::in_memory().unwrap();
        let app = crate::create_router(crate::state::AppState::new(
            store,
            None,
            std::path::PathBuf::from("/tmp/admin-fallback.lbug"),
        ))
        .nest("/admin/api", crate::create_admin_router(test_admin_state()));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/admin/api/no-such-route")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let error = json["error"].as_str().unwrap();
        assert!(error.contains("unknown admin API route"), "{json}");
        assert!(!error.contains("server mode"), "{json}");
    }

    /// nw-881: `resume` must not un-drain the worker once shutdown has begun.
    #[tokio::test]
    async fn resume_is_refused_once_shutdown_starts() {
        let state = test_admin_state();
        state.drained.store(true, Ordering::SeqCst);
        let app = Router::new()
            .route("/admin/api/resume", post(resume))
            .with_state(Arc::clone(&state));
        let call = |app: Router| async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/resume")
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        };

        // Before shutdown, resume still works.
        assert_eq!(call(app.clone()).await.status(), StatusCode::OK);
        assert!(!state.drained.load(Ordering::SeqCst));

        state.drained.store(true, Ordering::SeqCst);
        state.shutdown_started.store(true, Ordering::SeqCst);
        assert_eq!(
            call(app).await.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "resume must be refused once shutdown has started"
        );
        assert!(
            state.drained.load(Ordering::SeqCst),
            "a refused resume must leave the pool drained"
        );
    }

    #[test]
    fn admin_mutation_admission_is_shutdown_visible_and_fail_closed() {
        let state = test_admin_state();
        let admission = AdminMutationAdmission::admit(&state).expect("admit before shutdown");
        assert_eq!(state.active_writes.load(Ordering::SeqCst), 1);

        state.shutdown_started.store(true, Ordering::SeqCst);
        let error = AdminMutationAdmission::admit(&state)
            .err()
            .expect("new admin mutation must be refused after shutdown");
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.active_writes.load(Ordering::SeqCst), 1);

        drop(admission);
        assert_eq!(state.active_writes.load(Ordering::SeqCst), 0);
    }

    /// Every DURABLE admin mutation must be shutdown-visible, not just repo
    /// removal. The drain counts `active_writes` and exits when it reaches
    /// zero; a route that starts durable work without an admission is
    /// invisible to that count and cannot be refused, so it can begin a queue,
    /// config or graph mutation after the daemon has decided to stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_durable_admin_mutation_is_refused_once_shutdown_starts() {
        // (method, path, body) for each durable mutation surface.
        let routes: Vec<(&str, &str, &str)> = vec![
            ("DELETE", "/admin/api/repos/some-repo", ""),
            (
                "POST",
                "/admin/api/repos",
                r#"{"path":"/tmp/x","url":"https://example.com/x"}"#,
            ),
            ("POST", "/admin/api/repos/some-repo/reindex", ""),
            ("POST", "/admin/api/dead-letter/some-id/retry", ""),
            ("POST", "/admin/api/dead-letter/some-id/dismiss", ""),
            ("POST", "/admin/api/config/reload", ""),
            (
                "POST",
                "/admin/api/device/approve",
                r#"{"user_code":"ABCD-EFGH"}"#,
            ),
        ];

        for (method, path, body) in routes {
            let state = test_admin_state();
            state.shutdown_started.store(true, Ordering::SeqCst);
            let app = Router::new()
                .route("/admin/api/repos/{id}", delete(remove_repo))
                .route("/admin/api/repos", post(add_repo))
                .route("/admin/api/repos/{id}/reindex", post(trigger_reindex))
                .route("/admin/api/dead-letter/{id}/retry", post(retry_dead_letter))
                .route(
                    "/admin/api/dead-letter/{id}/dismiss",
                    post(dismiss_dead_letter),
                )
                .route("/admin/api/config/reload", post(reload_config))
                .route("/admin/api/device/approve", post(device_approve))
                .with_state(Arc::clone(&state));

            let response = app
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("Authorization", "Bearer test-admin-token")
                        .header("Content-Type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{method} {path} must be refused once shutdown has started"
            );
            assert_eq!(
                state.active_writes.load(Ordering::SeqCst),
                0,
                "{method} {path} must not leak an admission when refused"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborted_remove_request_keeps_admission_until_blocked_writer_finishes() {
        let gate = nestweaver_engine::write_gate::WriteGate::new();
        let blocker = gate.lock("test_block_admin_remove").await;
        // nw-878: an id that names nothing is a 404 before any graph work, so
        // really index a repo to make the removal reach the held write gate.
        let (mut state, _config) = state_with_indexed("", &["https://example.com/missing-repo"]);
        Arc::get_mut(&mut state)
            .expect("test owns the only state Arc")
            .write_gate = Some(gate.clone());
        let active_writes = Arc::clone(&state.active_writes);
        let missing_uid = nestweaver_schema::repo_uid("test", "https://example.com/missing-repo");
        let app = Router::new()
            .route("/admin/api/repos/{id}", delete(remove_repo))
            .with_state(state);

        let request = tokio::spawn(
            app.oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/repos/{missing_uid}"))
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            ),
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while gate.waiting() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("admin graph worker must block on the held write gate");
        assert_eq!(active_writes.load(Ordering::SeqCst), 1);

        request.abort();
        let _ = request.await;
        tokio::task::yield_now().await;
        assert_eq!(
            active_writes.load(Ordering::SeqCst),
            1,
            "request cancellation must not release the mutation admission"
        );
        assert_eq!(gate.waiting(), 1, "the owned mutation must still be alive");

        drop(blocker);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while active_writes.load(Ordering::SeqCst) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owned mutation must finish and release admission");
        assert_eq!(gate.waiting(), 0);
    }

    /// nw-654 follow-up: a hermetic stand-in for `state::system_resolver()`,
    /// used as every test helper's DEFAULT so a future `add_repo` test built
    /// on `admin_state_with_auth` can't reintroduce the real-DNS flake by
    /// omission. Resolves every hostname to a fixed, non-internal address —
    /// tests that need a specific resolution (e.g. an internal address, to
    /// exercise the SSRF guard) build their own `AdminState` with an
    /// explicit `resolver` instead of going through this helper.
    fn test_resolver() -> crate::state::HostResolver {
        std::sync::Arc::new(|_host: &str| Ok(vec!["93.184.216.34".parse().unwrap()]))
    }

    fn admin_state_with_auth(auth_token: Option<String>) -> Arc<AdminState> {
        let dir = tempfile::tempdir().expect("create tempdir");
        let db_path = dir.path().join("test.lbug");
        // Leak the tempdir so it lives as long as the store.
        std::mem::forget(dir);
        admin_state_over(db_path, auth_token)
    }

    /// Admin state over the graph DB at `db_path` (which may already hold
    /// indexed repos).
    fn admin_state_over(
        db_path: std::path::PathBuf,
        auth_token: Option<String>,
    ) -> Arc<AdminState> {
        let store =
            nestweaver_store::GraphStore::open_or_create(&db_path).expect("open test store");
        let db_path_clone = db_path.clone();
        Arc::new(AdminState {
            runtime_repo_configs: Default::default(),
            reload_enqueue_debt: Default::default(),
            runtime_retrieval_weights: Default::default(),
            startup_authz: Default::default(),
            admin_token: "test-admin-token".to_string(),
            auth_token,
            device_flow: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            daemon_store: Arc::new(store),
            tantivy: None,
            instance_id: "test".to_string(),
            start_time: std::time::Instant::now(),
            active_reads: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            active_writes: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            shutdown_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mcp_sessions: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            drained: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            indexing_queue_depth: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            db_path: db_path_clone,
            config_path: None,
            scheduler_tx: None,
            webhook_allowed_repos: None,
            webhook_repo_branches: None,
            webhook_repo_urls: None,
            write_gate: None,
            job_queue: None,
            resolver: test_resolver(),
            advertised_authority: None,
            auth_failure_limiter: None,
        })
    }

    #[test]
    fn acquire_job_queue_uses_shared_connection_when_wired() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.lbug");
        let jobs_path = nestweaver_engine::sidecar_path(&db_path, ".jobs.sqlite");
        let shared = Arc::new(Mutex::new(
            nestweaver_engine::jobs::JobQueue::open(&jobs_path).expect("open jobs"),
        ));
        // Enqueue through the shared connection.
        {
            let q = shared.lock().unwrap();
            q.upsert(
                "repo1",
                "https://example.com/repo1",
                nestweaver_engine::jobs::JobTrigger::Unindexed,
                None,
            )
            .expect("upsert");
        }
        let opt = Some(Arc::clone(&shared));

        let handle = acquire_job_queue(&opt, &db_path).expect("acquire");
        // Must return the SHARED variant — never open a second connection that
        // would race the worker's WAL checkpoint (the SIGBUS regression).
        assert!(matches!(handle, JobQueueHandle::Shared(_)));
        // And it operates on the same data enqueued above.
        assert_eq!(handle.queue_depth().expect("depth").pending, 1);
    }

    /// nw-924: a poisoned shared queue mutex must not take admin routes down;
    /// the guard is recovered, the data is intact, and the poison is cleared.
    #[test]
    fn acquire_job_queue_recovers_a_poisoned_shared_mutex() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.lbug");
        let jobs_path = nestweaver_engine::sidecar_path(&db_path, ".jobs.sqlite");
        let shared = Arc::new(Mutex::new(
            nestweaver_engine::jobs::JobQueue::open(&jobs_path).expect("open jobs"),
        ));
        shared
            .lock()
            .unwrap()
            .upsert(
                "repo1",
                "https://example.com/repo1",
                nestweaver_engine::jobs::JobTrigger::Unindexed,
                None,
            )
            .expect("upsert");
        let poisoner = Arc::clone(&shared);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the job queue mutex");
        })
        .join();
        assert!(shared.is_poisoned(), "fixture must poison the mutex");

        let opt = Some(Arc::clone(&shared));
        let handle = acquire_job_queue(&opt, &db_path).expect("acquire must recover");
        assert!(matches!(handle, JobQueueHandle::Shared(_)));
        assert_eq!(handle.queue_depth().expect("depth").pending, 1);
        drop(handle);
        assert!(!shared.is_poisoned(), "the poison flag must be cleared");
    }

    #[test]
    fn acquire_job_queue_falls_back_when_not_wired() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.lbug");
        let handle = acquire_job_queue(&None, &db_path).expect("acquire");
        assert!(matches!(handle, JobQueueHandle::Owned(_)));
        assert_eq!(handle.queue_depth().expect("depth").pending, 0);
    }

    #[tokio::test]
    async fn admin_repo_list_reports_exact_grouped_symbol_counts() {
        let state = test_admin_state();
        let url = "https://example.test/counted";
        insert_indexed_repo(&state, url);
        let uid = nestweaver_schema::repo_uid("test", url);
        for index in 0..2 {
            state
                .daemon_store
                .insert_symbol(&nestweaver_schema::Symbol {
                    uid: format!("sym:test:{index}"),
                    name: format!("name{index}"),
                    kind: nestweaver_schema::SymbolKind::Function,
                    repo_uid: uid.clone(),
                    file_path: "src/main.rs".into(),
                    start_line: 1,
                    end_line: 1,
                    signature: String::new(),
                    summary: None,
                    content_hash: String::new(),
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
        }
        let app = Router::new()
            .route("/admin/api/repos", get(list_repos))
            .with_state(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/repos")
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows[0]["id"], uid);
        assert_eq!(rows[0]["symbol_count"], 2);
    }

    fn test_router() -> Router {
        let state = test_admin_state();
        Router::new()
            .route("/admin/api/status", get(get_status))
            .route("/admin/api/repos", get(list_repos))
            .route("/admin/api/queue", get(get_queue))
            .route("/admin/api/drain/status", get(drain_status))
            .route("/admin/api/metrics", get(metrics))
            .with_state(state)
    }

    #[tokio::test]
    async fn metrics_requires_admin_token() {
        // The admin router is nested onto the network MCP listener, so
        // /admin/api/metrics must not leak operational counters unauthenticated.
        crate::routes::metrics::init_metrics();
        let app = test_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn metrics_with_valid_admin_token() {
        crate::routes::metrics::init_metrics();
        let app = test_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/metrics")
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn status_requires_admin_token() {
        let app = test_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn status_with_valid_admin_token() {
        let app = test_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/status")
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// nw-oy9s: wrong admin tokens count against the server's shared
    /// failed-authentication budget. The 31st from one peer is answered 429
    /// with `Retry-After`; the valid admin token from the same peer still
    /// answers 200 (counterweight: success never consults the limiter).
    #[tokio::test]
    async fn wrong_admin_tokens_are_throttled_per_peer_and_a_valid_token_still_passes() {
        let mut state = test_admin_state();
        Arc::get_mut(&mut state).unwrap().auth_failure_limiter = Some(Arc::new(
            nestweaver_schema::http_auth::AuthRateLimiter::for_auth_failures(),
        ));
        let app = Router::new()
            .route("/admin/api/status", get(get_status))
            .with_state(state);
        let peer: std::net::SocketAddr = "192.0.2.7:40000".parse().unwrap();
        let call = |token: &str| {
            Request::builder()
                .uri("/admin/api/status")
                .header("Authorization", format!("Bearer {token}"))
                .extension(axum::extract::ConnectInfo(peer))
                .body(Body::empty())
                .unwrap()
        };
        for _ in 0..nestweaver_schema::http_auth::AUTH_FAILURE_LIMIT_PER_MIN {
            let resp = app.clone().oneshot(call("wrong-token")).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        let resp = app.clone().oneshot(call("wrong-token")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_some()
        );
        let resp = app.oneshot(call("test-admin-token")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// nw-917: the auth-scheme is case-insensitive (RFC 9110), so a lowercase
    /// or uppercase `bearer` with the right admin token is accepted, while a
    /// wrong token or another scheme is still refused.
    #[tokio::test]
    async fn admin_bearer_scheme_is_case_insensitive() {
        for (header, expected) in [
            ("bearer test-admin-token", StatusCode::OK),
            ("BEARER test-admin-token", StatusCode::OK),
            ("bearer wrong-token", StatusCode::UNAUTHORIZED),
            ("Basic test-admin-token", StatusCode::UNAUTHORIZED),
        ] {
            let resp = test_router()
                .oneshot(
                    Request::builder()
                        .uri("/admin/api/status")
                        .header("Authorization", header)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), expected, "{header}");
        }
    }

    #[test]
    fn configured_branch_for_repo_reads_shared_branch_map() {
        let mut map = std::collections::HashMap::new();
        map.insert("github.com/org/repo".to_string(), "release".to_string());
        let branch_map = Some(Arc::new(std::sync::RwLock::new(map)));

        assert_eq!(
            configured_branch_for_repo(&branch_map, "github.com/org/repo"),
            Some("release".to_string())
        );
        assert_eq!(configured_branch_for_repo(&branch_map, "missing"), None);
    }

    #[tokio::test]
    async fn repos_returns_json() {
        let app = test_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/repos")
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn drain_status_shows_not_drained() {
        let app = test_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/drain/status")
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: DrainStatus = serde_json::from_slice(&body).unwrap();
        assert!(!status.drained);
    }

    #[tokio::test]
    async fn admin_queue_and_status_agree_on_persisted_work_and_unavailability() {
        let state = test_admin_state();
        state.drained.store(true, Ordering::Relaxed);
        state.indexing_queue_depth.store(29, Ordering::Relaxed);
        let queue = queue_for(&state);
        for id in ["repo-a", "repo-b"] {
            queue
                .upsert(
                    id,
                    &format!("file:///tmp/{id}"),
                    nestweaver_engine::jobs::JobTrigger::Webhook,
                    None,
                )
                .unwrap();
        }

        async fn verify(state: &Arc<AdminState>, pending: i64, running: i64) {
            let (status, body) = call(state, "GET", "/admin/api/status").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let overview: serde_json::Value = serde_json::from_str(&body).unwrap();
            let (status, body) = call(state, "GET", "/admin/api/queue").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let queue: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(overview["queue_depth"], pending + running);
            assert_eq!(overview["queue"]["pending"], pending);
            assert_eq!(overview["queue"]["running"], running);
            assert_eq!(queue["depth"], pending + running);
            assert_eq!(queue["pending"], pending);
            assert_eq!(
                queue["running"].as_array().unwrap().len(),
                usize::try_from(running).unwrap()
            );
            assert_eq!(queue["drained"], true);
            assert_eq!(overview["writer_operation"], serde_json::Value::Null);
        }

        verify(&state, 2, 0).await;
        let first = queue.claim_next(0).unwrap().unwrap();
        verify(&state, 1, 1).await;
        queue
            .complete(first.id, &first.repo_id, first.claimed_by.as_deref())
            .unwrap();
        verify(&state, 1, 0).await;
        let second = queue.claim_next(0).unwrap().unwrap();
        queue
            .complete(second.id, &second.repo_id, second.claimed_by.as_deref())
            .unwrap();
        verify(&state, 0, 0).await;

        drop(queue);
        break_job_queue(&state);
        for route in ["/admin/api/status", "/admin/api/queue"] {
            let (status, body) = call(&state, "GET", route).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(body.contains("index job queue is unavailable"), "{body}");
        }
        repair_job_queue(&state);
        verify(&state, 0, 0).await;
    }

    #[tokio::test]
    async fn admin_status_reports_repository_freshness_and_actual_gate_owner() {
        let mut state = test_admin_state();
        let gate = nestweaver_engine::WriteGate::new();
        Arc::get_mut(&mut state).unwrap().write_gate = Some(gate.clone());
        for (id, sha, behind) in [
            ("fresh", "sha-a", 0),
            ("stale", "sha-b", 3),
            ("unindexed", "", 0),
        ] {
            state
                .daemon_store
                .insert_repo(&nestweaver_schema::Repo {
                    uid: format!("repo:test:{id}"),
                    url: format!("https://example.test/org/{id}"),
                    indexed_sha: sha.to_string(),
                    staleness_commits_behind: behind,
                    instance_id: "test".to_string(),
                    name: None,
                    root_path: None,
                })
                .unwrap();
        }
        let lease = gate.lock("fixture_publication").await;
        let (status, body) = call(&state, "GET", "/admin/api/status").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["repos"]["total"], 3);
        assert_eq!(response["repos"]["indexed"], 2);
        assert_eq!(response["repos"]["stale"], 1);
        assert_eq!(response["writer_operation"], "fixture_publication");
        drop(lease);
        let (_, body) = call(&state, "GET", "/admin/api/status").await;
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["writer_operation"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn add_repo_persists_instance_config() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let config_path = dir.path().join("instance.toml");
        std::fs::write(
            &config_path,
            r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "/tmp/snapshots"

[workspace]
backend = "local"
path = "/tmp/workspace"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "text-embedding-3-small"
summary_model = "gpt-4o-mini"

[git]
credential_method = "ssh"

[[repos]]
url = "https://github.com/example/existing"
"#,
        )
        .unwrap();
        let store =
            nestweaver_store::GraphStore::open_or_create(&db_path).expect("open test store");
        let state = Arc::new(AdminState {
            runtime_repo_configs: Default::default(),
            reload_enqueue_debt: Default::default(),
            runtime_retrieval_weights: Default::default(),
            startup_authz: Default::default(),
            admin_token: "test-admin-token".to_string(),
            auth_token: Some("test-query-token".to_string()),
            device_flow: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            daemon_store: Arc::new(store),
            tantivy: None,
            instance_id: "test".to_string(),
            start_time: std::time::Instant::now(),
            active_reads: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            active_writes: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            shutdown_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mcp_sessions: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            drained: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            indexing_queue_depth: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            db_path,
            config_path: Some(config_path.clone()),
            scheduler_tx: None,
            webhook_allowed_repos: None,
            webhook_repo_branches: None,
            webhook_repo_urls: None,
            write_gate: None,
            job_queue: None,
            // nw-654: `test_resolver()` rather than `state::system_resolver()`
            // — this test asserts on config persistence, not on DNS behaviour,
            // and the real resolver made it depend on live network access.
            resolver: test_resolver(),
            advertised_authority: None,
            auth_failure_limiter: None,
        });

        let app = Router::new()
            .route("/admin/api/repos", post(add_repo))
            .with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/repos")
                    .header("Authorization", "Bearer test-admin-token")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        r#"{"url":"https://github.com/example/new","branch":"main"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap();
        assert!(cfg.repos.iter().any(|repo| {
            repo.url == "https://github.com/example/new" && repo.branch.as_deref() == Some("main")
        }));
    }

    const CONFIG_HEAD: &str = r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "/tmp/snapshots"

[workspace]
backend = "local"
path = "/tmp/workspace"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "text-embedding-3-small"
summary_model = "gpt-4o-mini"

[git]
credential_method = "ssh"
"#;

    /// Admin state wired to a fresh instance config containing `repos_toml`.
    fn state_with_config(repos_toml: &str) -> (Arc<AdminState>, std::path::PathBuf) {
        state_with_indexed(repos_toml, &[])
    }

    /// As [`state_with_config`], with each of `indexed_urls` REALLY indexed
    /// into the graph (a hand-inserted bare repo node is not a valid input to
    /// the deletion path).
    fn state_with_indexed(
        repos_toml: &str,
        indexed_urls: &[&str],
    ) -> (Arc<AdminState>, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("instance.toml");
        std::fs::write(&config_path, format!("{CONFIG_HEAD}\n{repos_toml}")).unwrap();
        let db_path = dir.path().join("test.lbug");
        for (i, url) in indexed_urls.iter().enumerate() {
            let src = dir.path().join(format!("src{i}"));
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(
                src.join("main.js"),
                format!("function f{i}() {{ return {i}; }}"),
            )
            .unwrap();
            nestweaver_engine::index_directory(&src, &db_path, "test", url, "sha-1").unwrap();
        }
        std::mem::forget(dir);
        let mut state = admin_state_over(db_path, Some("test-query-token".to_string()));
        Arc::get_mut(&mut state).unwrap().config_path = Some(config_path.clone());
        *state.runtime_repo_configs.write().unwrap() =
            nestweaver_engine::worker::runtime_repo_configs(
                &nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap(),
            );
        (state, config_path)
    }

    fn insert_indexed_repo(state: &AdminState, url: &str) {
        state
            .daemon_store
            .insert_repo(&nestweaver_schema::Repo {
                uid: nestweaver_schema::repo_uid("test", url),
                url: url.to_string(),
                indexed_sha: "sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
    }

    fn queue_for(state: &AdminState) -> nestweaver_engine::jobs::JobQueue {
        nestweaver_engine::jobs::JobQueue::open(&nestweaver_engine::sidecar_path(
            &state.db_path,
            ".jobs.sqlite",
        ))
        .unwrap()
    }

    fn dead_letter(q: &nestweaver_engine::jobs::JobQueue, id: &str, branch: Option<&str>) {
        q.upsert(
            id,
            id,
            nestweaver_engine::jobs::JobTrigger::Unindexed,
            branch,
        )
        .unwrap();
        let job = q.claim_next(0).unwrap().unwrap();
        q.fail(job.id, job.claimed_by.as_deref(), "boom", true)
            .unwrap();
    }

    async fn call(state: &Arc<AdminState>, method: &str, uri: &str) -> (StatusCode, String) {
        let app = Router::new()
            .route("/admin/api/repos", get(list_repos))
            .route("/admin/api/queue", get(get_queue))
            .route("/admin/api/status", get(get_status))
            .route("/admin/api/repos/{id}", delete(remove_repo))
            .route("/admin/api/config/reload", post(reload_config))
            .with_state(Arc::clone(state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn remove_and_readd_refresh_runtime_strategy_without_reload() {
        let url = "https://example.com/org/runtime";
        let (state, path) = state_with_config(&format!(
            "[[repos]]\nurl = \"{url}\"\ntype = \"vault\"\nexclude = [\"hidden/**\"]\nunskip = [\"vendor\"]\n"
        ));
        let id = nestweaver_engine::jobs::canonical_repo_id(url);
        assert_eq!(
            state.runtime_repo_configs.read().unwrap()[&id].repo_type,
            nestweaver_engine::config::RepoType::Vault
        );
        let _ = remove_repo_owned(state.clone(), url.into()).await.unwrap();
        assert!(!state.runtime_repo_configs.read().unwrap().contains_key(&id));
        let _ = add_repo_owned(
            state.clone(),
            AddRepoRequest {
                url: url.into(),
                branch: None,
            },
        )
        .await
        .unwrap();
        let cfg = nestweaver_engine::InstanceConfig::from_file(&path).unwrap();
        let expected = nestweaver_engine::worker::runtime_repo_configs(&cfg);
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), expected);
        assert_eq!(
            expected[&id].repo_type,
            nestweaver_engine::config::RepoType::Code
        );
        assert!(expected[&id].policy.exclude.is_empty());
        assert!(expected[&id].policy.unskip.is_empty());
        assert_eq!(
            queue_for(&state).job_for_repo(&id).unwrap().unwrap().status,
            nestweaver_engine::jobs::JobStatus::Pending
        );
    }

    #[tokio::test]
    async fn acknowledged_add_and_reload_share_persisted_policy_and_branch() {
        let url = "https://example.com/org/policy";
        let (state, path) = state_with_config(&format!(
            "[[repos]]\nurl = \"{url}\"\nbranch = \"kept\"\nexclude = [\"hidden/**\"]\nunskip = [\"vendor\"]\n"
        ));
        let _ = add_repo_owned(
            state.clone(),
            AddRepoRequest {
                url: url.into(),
                branch: Some("ignored-duplicate".into()),
            },
        )
        .await
        .unwrap();
        let cfg = nestweaver_engine::InstanceConfig::from_file(&path).unwrap();
        let expected = nestweaver_engine::worker::runtime_repo_configs(&cfg);
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), expected);
        let id = nestweaver_engine::jobs::canonical_repo_id(url);
        assert_eq!(
            queue_for(&state)
                .job_for_repo(&id)
                .unwrap()
                .unwrap()
                .branch
                .as_deref(),
            Some("kept")
        );
        let _ = reload_config_owned(state.clone()).await.unwrap();
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), expected);
    }

    #[tokio::test]
    async fn concurrent_add_and_reload_serialize_runtime_admission() {
        let url = "https://example.com/org/concurrent-runtime";
        let (mut state, path) = state_with_config("");
        Arc::get_mut(&mut state).unwrap().write_gate = Some(nestweaver_engine::WriteGate::new());
        // Hold the actual authority while both operations enter admission, then
        // let FIFO order decide. Either legal ordering must converge on disk.
        let held = state.write_gate.as_ref().unwrap().lock("test").await;
        let adding = {
            let state = state.clone();
            tokio::spawn(async move {
                add_repo_owned(
                    state,
                    AddRepoRequest {
                        url: url.into(),
                        branch: Some("main".into()),
                    },
                )
                .await
            })
        };
        let reloading = {
            let state = state.clone();
            tokio::spawn(async move { reload_config_owned(state).await })
        };
        tokio::task::yield_now().await;
        drop(held);
        let _ = adding.await.unwrap().unwrap();
        let _ = reloading.await.unwrap().unwrap();
        let expected = nestweaver_engine::worker::runtime_repo_configs(
            &nestweaver_engine::InstanceConfig::from_file(&path).unwrap(),
        );
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), expected);
        let id = nestweaver_engine::jobs::canonical_repo_id(url);
        assert!(expected.contains_key(&id));
        assert_eq!(
            queue_for(&state)
                .job_for_repo(&id)
                .unwrap()
                .unwrap()
                .branch
                .as_deref(),
            Some("main")
        );
    }

    #[tokio::test]
    async fn removal_returns_500_when_shared_queue_cancellation_cannot_open() {
        let url = "https://example.com/org/cancellation-error";
        let (state, path) = state_with_indexed(&format!("[[repos]]\nurl = \"{url}\"\n"), &[url]);
        let uid = state.daemon_store.list_repos(None).unwrap()[0].uid.clone();
        let before = std::fs::read_to_string(&path).unwrap();
        let runtime_before = state.runtime_repo_configs.read().unwrap().clone();
        // Graph UID resolution returns before queue access; making the queue
        // sidecar unopenable therefore targets the cancellation stage, not
        // unrelated target discovery. (A poisoned shared mutex used to stand in
        // for this, but poison is now recovered on purpose — nw-924 — so it no
        // longer makes the queue unavailable.) With no shared queue wired the
        // handler opens the sidecar itself; a directory in its place cannot be
        // opened as a SQLite database.
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        let _ = std::fs::remove_file(&jobs_path);
        let _ = std::fs::remove_file(format!("{}-wal", jobs_path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", jobs_path.display()));
        std::fs::create_dir_all(&jobs_path).unwrap();
        let (status, body) = call(&state, "DELETE", &format!("/admin/api/repos/{uid}")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(body.contains("open job queue for removal"), "{body}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), runtime_before);
        assert!(state.daemon_store.lookup_repo(&uid).unwrap().is_some());
    }

    /// nw-878: a dead-lettered repo that never produced a graph node is
    /// removable (by config name or by its canonical URL id); its config entry
    /// and job are gone afterwards; ids that name nothing are 404, not "removed".
    #[tokio::test]
    async fn remove_repo_removes_never_indexed_repo_and_404s_unknown_ids() {
        let (state, config_path) = state_with_config(
            r#"
[[repos]]
url = "https://example.com/org/poison.git"
name = "poison"

[[repos]]
url = "https://example.com/org/queued"
"#,
        );
        {
            let q = queue_for(&state);
            dead_letter(&q, "https://example.com/org/poison", None);
            q.upsert(
                "https://example.com/org/queued",
                "https://example.com/org/queued",
                nestweaver_engine::jobs::JobTrigger::Unindexed,
                None,
            )
            .unwrap();
        }

        let (status, body) = call(&state, "DELETE", "/admin/api/repos/poison").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(
            &state,
            "DELETE",
            "/admin/api/repos/https%3A%2F%2Fexample.com%2Forg%2Fqueued",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let cfg = nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap();
        assert!(cfg.repos.is_empty(), "config entries must be removed");
        let q = queue_for(&state);
        assert!(q.dead_letters().unwrap().is_empty());
        for id in [
            "https://example.com/org/poison",
            "https://example.com/org/queued",
        ] {
            assert_eq!(
                q.job_for_repo(id).unwrap().unwrap().status,
                nestweaver_engine::jobs::JobStatus::Cancelled
            );
        }

        // Already removed, and never-existed ids, are 404.
        for id in ["poison", "judge-nonexistent-xyz"] {
            let (status, _) = call(&state, "DELETE", &format!("/admin/api/repos/{id}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
        }
    }

    /// nw-912: reload cancels pending jobs for repos no longer in config, and
    /// leaves declared repos' jobs alone.
    #[tokio::test]
    async fn reload_cancels_jobs_for_repos_removed_from_config() {
        let (state, _config_path) = state_with_config(
            r#"
[[repos]]
url = "https://example.com/org/kept"
"#,
        );
        {
            let q = queue_for(&state);
            // A dead letter for an undeclared repo must not stay retryable
            // (dead-lettered first: `dead_letter` claims the next pending job).
            dead_letter(&q, "https://example.com/org/removed-dead", None);
            for id in [
                "https://example.com/org/kept",
                "https://example.com/org/removed",
            ] {
                q.upsert(id, id, nestweaver_engine::jobs::JobTrigger::Unindexed, None)
                    .unwrap();
            }
        }
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("2 jobs cancelled"), "{body}");
        let q = queue_for(&state);
        let st = |id: &str| q.job_for_repo(id).unwrap().unwrap().status;
        assert_eq!(
            st("https://example.com/org/removed"),
            nestweaver_engine::jobs::JobStatus::Cancelled
        );
        assert_eq!(
            st("https://example.com/org/removed-dead"),
            nestweaver_engine::jobs::JobStatus::Cancelled
        );
        assert_eq!(
            st("https://example.com/org/kept"),
            nestweaver_engine::jobs::JobStatus::Pending
        );
    }

    /// nw-924: reload over a poisoned shared queue still queues the new repo
    /// and says so (before, the queue was silently dropped and the summary still
    /// claimed "1 new repos queued").
    #[tokio::test]
    async fn reload_queues_new_repos_after_the_shared_queue_was_poisoned() {
        let url = "https://example.com/org/fresh";
        let (mut state, _config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        let shared = Arc::new(Mutex::new(
            nestweaver_engine::jobs::JobQueue::open(&jobs_path).unwrap(),
        ));
        let poisoner = Arc::clone(&shared);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the job queue mutex");
        })
        .join();
        assert!(shared.is_poisoned());
        Arc::get_mut(&mut state).expect("unique state").job_queue = Some(Arc::clone(&shared));

        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("1 new repos queued"), "{body}");
        assert!(!body.contains("could NOT be queued"), "{body}");
        let job = shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .job_for_repo(url)
            .unwrap();
        assert!(job.is_some(), "the new repo must really be in the queue");
    }

    /// nw-924: when the queue genuinely cannot be opened the summary must not
    /// claim the repo was queued.
    #[tokio::test]
    async fn reload_does_not_claim_a_repo_was_queued_when_the_queue_is_unavailable() {
        let url = "https://example.com/org/unreachable-queue";
        let (state, _config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        // A directory where the SQLite sidecar must be makes the open fail.
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        let _ = std::fs::remove_file(&jobs_path);
        let _ = std::fs::remove_file(format!("{}-wal", jobs_path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", jobs_path.display()));
        std::fs::create_dir_all(&jobs_path).unwrap();

        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("new repos queued"), "{body}");
        assert!(body.contains("1 repos could NOT be queued"), "{body}");
    }

    #[tokio::test]
    async fn reload_accepts_proportional_weights_and_retains_last_good_values() {
        let (state, path) = state_with_config("");
        std::fs::write(&path, format!("{CONFIG_HEAD}\n[embedding]\nweight_ppr = 0.8\nweight_bm25 = 0.5\nweight_semantic = 0.7\n")).unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let before = Some([0.8, 0.5, 0.7]);
        assert_eq!(*state.runtime_retrieval_weights.read().unwrap(), before);
        std::fs::write(&path, format!("{CONFIG_HEAD}\n[embedding]\nweight_ppr = 0.0\nweight_bm25 = 0.0\nweight_semantic = 0.0\n")).unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert!(body.contains("positive sum"), "{body}");
        assert_eq!(*state.runtime_retrieval_weights.read().unwrap(), before);
    }

    /// nw-838: the operator reload shares the daemon's validator. A config the
    /// validator refuses (here a url declared twice, next to a genuinely new
    /// repo) takes the error arm and leaves the running config untouched.
    #[tokio::test]
    async fn reload_refuses_a_duplicate_repo_url_and_keeps_the_running_config() {
        let url = "https://example.com/org/kept";
        let fresh = "https://example.com/org/fresh";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        let keys = |state: &AdminState| {
            let mut keys: Vec<String> = state
                .runtime_repo_configs
                .read()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            keys.sort();
            keys
        };
        let before = keys(&state);
        assert_eq!(before.len(), 1);
        std::fs::write(
            &config_path,
            format!(
                "{CONFIG_HEAD}\n[[repos]]\nurl = \"{url}\"\n[[repos]]\nurl = \"{fresh}\"\n\
                 [[repos]]\nurl = \"{url}\"\n"
            ),
        )
        .unwrap();

        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert!(body.contains("duplicate [[repos]] url"), "{body}");
        assert_eq!(keys(&state), before, "the running config must not change");
    }

    /// Index `url` for the reload tests below: a node in the graph and a
    /// succeeded job row, so only a settings change can make it eligible.
    fn indexed_with_succeeded_job(state: &AdminState, url: &str) {
        insert_indexed_repo(state, url);
        let q = queue_for(state);
        q.upsert(url, url, nestweaver_engine::jobs::JobTrigger::Poll, None)
            .unwrap();
        let job = q.claim_next(0).unwrap().unwrap();
        q.complete(job.id, &job.repo_id, job.claimed_by.as_deref())
            .unwrap();
    }

    /// Put a directory where the jobs sidecar belongs (the file moves to
    /// `.aside`), so the queue cannot be opened.
    fn break_job_queue(state: &AdminState) {
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        std::fs::rename(&jobs_path, jobs_path.with_extension("aside")).unwrap();
        std::fs::create_dir_all(&jobs_path).unwrap();
    }

    fn repair_job_queue(state: &AdminState) {
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        std::fs::remove_dir_all(&jobs_path).unwrap();
        std::fs::rename(jobs_path.with_extension("aside"), &jobs_path).unwrap();
    }

    #[tokio::test]
    async fn reload_refuses_authorization_change_before_applying_repo_settings() {
        let url = "https://example.com/org/test";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        let before = state.runtime_repo_configs.read().unwrap().clone();
        std::fs::write(&config_path, format!("{CONFIG_HEAD}\n[authz.rules]\ntest_token = [\"*\"]\n[[repos]]\nurl = \"{url}\"\nexclude = [\"private/**\"]\n")).unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("authorization changes require a daemon restart"));
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), before);
    }

    #[tokio::test]
    async fn reload_refuses_project_grant_change_before_applying_repo_settings() {
        let url = "https://example.com/org/project-grant-reload";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        let before = state.runtime_repo_configs.read().unwrap().clone();
        std::fs::write(
            &config_path,
            format!(
                "{CONFIG_HEAD}\n[authz.project_rules]\ntest_token = [\"proj:default:0123456789ab\"]\n[[repos]]\nurl = \"{url}\"\nexclude = [\"private/**\"]\n"
            ),
        )
        .unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("authorization changes require a daemon restart"));
        assert_eq!(*state.runtime_repo_configs.read().unwrap(), before);
    }

    #[tokio::test]
    async fn reload_refuses_loopback_ui_authorization_override_change() {
        let (state, config_path) = state_with_config("");
        std::fs::write(
            &config_path,
            format!("{CONFIG_HEAD}\n[authz]\nallow_unrestricted_loopback_ui = true\n"),
        )
        .unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("authorization changes require a daemon restart"));
    }

    /// nw-932: a settings-only change whose enqueue failed is retried by the
    /// next reload even though the config file is unchanged, and a third
    /// identical reload does not queue it again.
    #[tokio::test]
    async fn reload_retries_settings_only_change_after_failed_enqueue() {
        let url = "https://example.com/org/settings-only";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        indexed_with_succeeded_job(&state, url);
        // Only a runtime setting changes: the repo type.
        std::fs::write(
            &config_path,
            format!("{CONFIG_HEAD}\n[[repos]]\nurl = \"{url}\"\ntype = \"vault\"\n"),
        )
        .unwrap();

        break_job_queue(&state);
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("1 repos could NOT be queued"), "{body}");
        repair_job_queue(&state);

        // Identical file, repaired queue: the owed enqueue happens.
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("could NOT be queued"), "{body}");
        assert!(body.contains("1 repos re-queued"), "{body}");
        let job = queue_for(&state).job_for_repo(url).unwrap().unwrap();
        assert_eq!(job.status, nestweaver_engine::jobs::JobStatus::Pending);

        // Debt paid: a third identical reload queues nothing.
        {
            let q = queue_for(&state);
            let job = q.claim_next(0).unwrap().unwrap();
            q.complete(job.id, &job.repo_id, job.claimed_by.as_deref())
                .unwrap();
        }
        let (_, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert!(!body.contains("re-queued"), "{body}");
        assert!(!body.contains("could NOT be queued"), "{body}");
        assert_eq!(
            queue_for(&state).job_for_repo(url).unwrap().unwrap().status,
            nestweaver_engine::jobs::JobStatus::Succeeded
        );
    }

    /// nw-932: the success message names a settings-only re-queue as such; it
    /// is not a branch change.
    #[tokio::test]
    async fn reload_words_a_settings_only_requeue_without_claiming_a_branch_change() {
        let url = "https://example.com/org/settings-wording";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        indexed_with_succeeded_job(&state, url);
        std::fs::write(
            &config_path,
            format!("{CONFIG_HEAD}\n[[repos]]\nurl = \"{url}\"\ntype = \"vault\"\n"),
        )
        .unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains("1 repos re-queued (branch or settings changed)"),
            "{body}"
        );
        assert!(!body.contains("(branch changed)"), "{body}");
    }

    /// nw-932: when the queue opens but the enqueue itself fails (the upsert is
    /// refused), the reload reports the repo as NOT queued, keeps it owed, and
    /// pays the debt on the next reload once the enqueue works. Treating the
    /// `Err` arm as a success clears the debt and fails this test.
    #[tokio::test]
    async fn reload_keeps_the_debt_when_the_enqueue_itself_fails() {
        let url = "https://example.com/org/enqueue-refused";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        indexed_with_succeeded_job(&state, url);
        std::fs::write(
            &config_path,
            format!("{CONFIG_HEAD}\n[[repos]]\nurl = \"{url}\"\ntype = \"vault\"\n"),
        )
        .unwrap();

        // The queue file stays openable; only writes to the jobs table fail.
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        {
            let conn = rusqlite::Connection::open(&jobs_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER nw932_refuse_insert BEFORE INSERT ON index_jobs
                 BEGIN SELECT RAISE(ABORT, 'enqueue refused'); END;
                 CREATE TRIGGER nw932_refuse_update BEFORE UPDATE ON index_jobs
                 BEGIN SELECT RAISE(ABORT, 'enqueue refused'); END;",
            )
            .unwrap();
        }
        let debt = |state: &AdminState| state.reload_enqueue_debt.lock().unwrap().len();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("1 repos could NOT be queued"), "{body}");
        assert!(!body.contains("re-queued"), "{body}");
        assert_eq!(debt(&state), 1, "the failed enqueue stays owed");
        assert_eq!(
            queue_for(&state).job_for_repo(url).unwrap().unwrap().status,
            nestweaver_engine::jobs::JobStatus::Succeeded
        );

        {
            let conn = rusqlite::Connection::open(&jobs_path).unwrap();
            conn.execute_batch(
                "DROP TRIGGER nw932_refuse_insert; DROP TRIGGER nw932_refuse_update;",
            )
            .unwrap();
        }
        let (_, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert!(body.contains("1 repos re-queued"), "{body}");
        assert_eq!(debt(&state), 0, "the owed enqueue is paid");
    }

    /// nw-932: a repo removed from the config no longer owes an enqueue.
    #[tokio::test]
    async fn reload_drops_enqueue_debt_for_a_repo_removed_from_the_config() {
        let url = "https://example.com/org/owes-then-removed";
        let kept = "https://example.com/org/kept-around";
        let (state, config_path) = state_with_config(&format!("[[repos]]\nurl = \"{url}\"\n"));
        indexed_with_succeeded_job(&state, url);
        std::fs::write(
            &config_path,
            format!("{CONFIG_HEAD}\n[[repos]]\nurl = \"{url}\"\ntype = \"vault\"\n"),
        )
        .unwrap();
        break_job_queue(&state);
        let (_, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert!(body.contains("could NOT be queued"), "{body}");
        let debt = |state: &AdminState| state.reload_enqueue_debt.lock().unwrap().len();
        assert_eq!(debt(&state), 1);
        repair_job_queue(&state);

        std::fs::write(
            &config_path,
            format!("{CONFIG_HEAD}\n[[repos]]\nurl = \"{kept}\"\n"),
        )
        .unwrap();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(debt(&state), 0, "the removed repo's debt must be dropped");
    }

    /// A repo whose enqueue failed (debt set) and which the URL guard then
    /// refuses must not keep owing an enqueue: the refusal ends the debt.
    /// Here the repo is quarantined when the debt is created (the guard is
    /// skipped for a quarantined repo), then released and refused.
    #[tokio::test]
    async fn reload_clears_the_debt_of_a_repo_the_url_guard_later_refuses() {
        let url = "http://localhost/org/internal";
        let (state, config_path) =
            state_with_config(&format!("[[repos]]\nurl = \"{url}\"\nbranch = \"new\"\n"));
        dead_letter(&queue_for(&state), url, Some("old"));
        let jobs_path = nestweaver_engine::sidecar_path(&state.db_path, ".jobs.sqlite");
        {
            let conn = rusqlite::Connection::open(&jobs_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER refuse_update BEFORE UPDATE ON index_jobs
                 BEGIN SELECT RAISE(ABORT, 'enqueue refused'); END;",
            )
            .unwrap();
        }
        let debt = |state: &AdminState| state.reload_enqueue_debt.lock().unwrap().len();
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(debt(&state), 1, "the refused write stays owed: {body}");

        {
            let conn = rusqlite::Connection::open(&jobs_path).unwrap();
            conn.execute_batch(
                "DROP TRIGGER refuse_update;
                 UPDATE index_jobs SET status = 'pending';",
            )
            .unwrap();
        }
        assert!(config_path.exists());
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(debt(&state), 0, "a refused repo owes nothing: {body}");
    }

    /// nw-913: reload leaves a dead-lettered repo quarantined (status and
    /// attempt budget untouched) but records a corrected branch for the
    /// explicit retry.
    #[tokio::test]
    async fn reload_keeps_dead_lettered_repo_quarantined() {
        let url = "https://example.com/org/poison";
        let (state, _config_path) =
            state_with_config(&format!("[[repos]]\nurl = \"{url}\"\nbranch = \"fixed\"\n"));
        let attempt_before = {
            let q = queue_for(&state);
            dead_letter(&q, url, Some("broken"));
            q.job_for_repo(url).unwrap().unwrap().attempt
        };
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("new repos queued"), "{body}");
        assert!(body.contains("1 dead-lettered"), "{body}");
        let job = queue_for(&state).job_for_repo(url).unwrap().unwrap();
        assert_eq!(job.status, nestweaver_engine::jobs::JobStatus::DeadLetter);
        assert_eq!(job.attempt, attempt_before);
        assert_eq!(job.branch.as_deref(), Some("fixed"));
    }

    /// nw-913: changing `branch` of an already-indexed repo and reloading
    /// re-enqueues it on the new branch and reports it; an unchanged reload
    /// queues nothing.
    #[tokio::test]
    async fn reload_requeues_indexed_repo_when_branch_changes() {
        let url = "https://example.com/org/indexed";
        let (state, _config_path) = state_with_config(&format!(
            "[[repos]]\nurl = \"{url}\"\nbranch = \"develop\"\n"
        ));
        state
            .daemon_store
            .insert_repo(&nestweaver_schema::Repo {
                uid: nestweaver_schema::repo_uid("test", url),
                url: url.to_string(),
                indexed_sha: "sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        {
            // The job last ran on `main` and succeeded.
            let q = queue_for(&state);
            q.upsert(
                url,
                url,
                nestweaver_engine::jobs::JobTrigger::Poll,
                Some("main"),
            )
            .unwrap();
            let job = q.claim_next(0).unwrap().unwrap();
            q.complete(job.id, &job.repo_id, job.claimed_by.as_deref())
                .unwrap();
        }
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains("1 repos re-queued (branch or settings changed)"),
            "{body}"
        );
        let job = queue_for(&state).job_for_repo(url).unwrap().unwrap();
        assert_eq!(job.status, nestweaver_engine::jobs::JobStatus::Pending);
        assert_eq!(job.branch.as_deref(), Some("develop"));

        // Unchanged branch: a second reload does not re-queue it again.
        {
            let q = queue_for(&state);
            let job = q.claim_next(0).unwrap().unwrap();
            q.complete(job.id, &job.repo_id, job.claimed_by.as_deref())
                .unwrap();
        }
        let (_, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert!(!body.contains("re-queued"), "{body}");
        assert_eq!(
            queue_for(&state).job_for_repo(url).unwrap().unwrap().status,
            nestweaver_engine::jobs::JobStatus::Succeeded
        );
    }

    /// nw-878: deleting an INDEXED repo by config name or by URL runs the same
    /// removal as the uid path: graph node, jobs and config entry all go.
    #[tokio::test]
    async fn remove_repo_by_name_or_url_removes_graph_data_too() {
        let (state, config_path) = state_with_indexed(
            r#"
[[repos]]
url = "https://example.com/org/by-name"
name = "by-name"

[[repos]]
url = "https://example.com/org/by-url.git"
"#,
            &[
                "https://example.com/org/by-name",
                "https://example.com/org/by-url",
            ],
        );
        let (status, body) = call(&state, "DELETE", "/admin/api/repos/by-name").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(
            &state,
            "DELETE",
            "/admin/api/repos/https%3A%2F%2Fexample.com%2Forg%2Fby-url",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert!(state.daemon_store.list_repos(None).unwrap().is_empty());
        let cfg = nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap();
        assert!(cfg.repos.is_empty());
    }

    #[tokio::test]
    async fn remove_repo_uses_displayed_fallback_names_without_guessing() {
        use nestweaver_engine::jobs::{JobStatus, JobTrigger, canonical_repo_id};
        use nestweaver_schema::repo_uid;

        let unique = "https://example.com/one/unique";
        let first = "https://example.com/one/shared";
        let second = "https://example.com/two/shared";
        let repos = [unique, first, second];
        let config = repos
            .iter()
            .map(|url| format!("[[repos]]\nurl = \"{url}\"\n"))
            .collect::<String>();
        let (state, config_path) = state_with_indexed(&config, &repos);
        let queue = queue_for(&state);
        for url in repos {
            queue
                .upsert(&canonical_repo_id(url), url, JobTrigger::Poll, None)
                .unwrap();
        }

        let (status, body) = call(&state, "GET", "/admin/api/repos").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let displayed: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert!(
            displayed
                .iter()
                .any(|repo| repo["url"] == unique && repo["name"] == "unique")
        );
        assert_eq!(
            displayed
                .iter()
                .filter(|repo| repo["name"] == "shared")
                .count(),
            2
        );

        for (name, expected) in [
            ("shared", StatusCode::CONFLICT),
            ("missing", StatusCode::NOT_FOUND),
        ] {
            let (status, body) = call(&state, "DELETE", &format!("/admin/api/repos/{name}")).await;
            assert_eq!(status, expected, "{body}");
            for url in repos {
                assert!(
                    state
                        .daemon_store
                        .lookup_repo(&repo_uid("test", url))
                        .unwrap()
                        .is_some()
                );
                let job = queue
                    .job_for_repo(&canonical_repo_id(url))
                    .unwrap()
                    .unwrap();
                assert_eq!(job.status, JobStatus::Pending);
            }
            assert_eq!(
                nestweaver_engine::InstanceConfig::from_file(&config_path)
                    .unwrap()
                    .repos
                    .len(),
                3
            );
        }

        let (status, body) = call(&state, "DELETE", "/admin/api/repos/unique").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let uid = repo_uid("test", first);
        let (status, body) = call(&state, "DELETE", &format!("/admin/api/repos/{uid}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for url in [unique, first] {
            assert!(
                state
                    .daemon_store
                    .lookup_repo(&repo_uid("test", url))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                queue
                    .job_for_repo(&canonical_repo_id(url))
                    .unwrap()
                    .unwrap()
                    .status,
                JobStatus::Cancelled
            );
        }
        let graph = state.daemon_store.list_repos(None).unwrap();
        assert_eq!(graph.len(), 1);
        assert_eq!(graph[0].url, second);
        let config = nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap();
        assert_eq!(config.repos.len(), 1);
        assert_eq!(config.repos[0].url, second);
        assert_eq!(
            queue
                .job_for_repo(&canonical_repo_id(second))
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Pending
        );
    }

    /// nw-878: an id naming two repos (duplicate name, or a name equal to
    /// another repo's URL) is a 409 listing candidates; nothing is removed.
    #[tokio::test]
    async fn remove_repo_with_ambiguous_id_is_409_and_removes_nothing() {
        let (state, config_path) = state_with_config(
            r#"
[[repos]]
url = "https://example.com/org/one"
name = "dup"

[[repos]]
url = "https://example.com/org/two"
name = "dup"

[[repos]]
url = "https://example.com/org/three"
name = "https://example.com/org/one"
"#,
        );
        for id in ["dup", "https%3A%2F%2Fexample.com%2Forg%2Fone"] {
            let (status, body) = call(&state, "DELETE", &format!("/admin/api/repos/{id}")).await;
            assert_eq!(status, StatusCode::CONFLICT, "{id}: {body}");
            assert!(
                body.contains("https://example.com/org/two") || body.contains("org/three"),
                "{body}"
            );
        }
        let cfg = nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap();
        assert_eq!(cfg.repos.len(), 3);
    }

    /// nw-878: an unreadable config is a 500, not a "not found".
    #[tokio::test]
    async fn remove_repo_with_unreadable_config_is_500_not_404() {
        let (state, config_path) = state_with_config("");
        std::fs::write(&config_path, "this is [not toml").unwrap();
        let (status, body) = call(&state, "DELETE", "/admin/api/repos/anything").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    }

    /// Setting an explicit branch must heal an already-indexed default branch.
    #[tokio::test]
    async fn reload_requeues_when_default_branch_becomes_explicit() {
        let url = "https://example.com/org/unrecorded";
        let (state, _config_path) =
            state_with_config(&format!("[[repos]]\nurl = \"{url}\"\nbranch = \"main\"\n"));
        insert_indexed_repo(&state, url);
        {
            let q = queue_for(&state);
            q.upsert(url, url, nestweaver_engine::jobs::JobTrigger::Poll, None)
                .unwrap();
            let job = q.claim_next(0).unwrap().unwrap();
            q.complete(job.id, &job.repo_id, job.claimed_by.as_deref())
                .unwrap();
        }
        let (status, body) = call(&state, "POST", "/admin/api/config/reload").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("re-queued"), "{body}");
        let job = queue_for(&state).job_for_repo(url).unwrap().unwrap();
        assert_eq!(job.status, nestweaver_engine::jobs::JobStatus::Pending);
        assert_eq!(job.branch.as_deref(), Some("main"));
    }

    /// Counterweight for nw-654: injecting a resolver must not weaken the
    /// SSRF guard. A hostname that resolves to an internal address (here,
    /// `10.0.0.1`, via the injected resolver rather than real DNS) is still
    /// rejected with 400.
    #[tokio::test]
    async fn add_repo_rejects_hostname_resolving_to_an_internal_address() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let config_path = dir.path().join("instance.toml");
        std::fs::write(
            &config_path,
            r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "/tmp/snapshots"

[workspace]
backend = "local"
path = "/tmp/workspace"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "text-embedding-3-small"
summary_model = "gpt-4o-mini"

[git]
credential_method = "ssh"
"#,
        )
        .unwrap();
        let store =
            nestweaver_store::GraphStore::open_or_create(&db_path).expect("open test store");
        let state = Arc::new(AdminState {
            runtime_repo_configs: Default::default(),
            reload_enqueue_debt: Default::default(),
            runtime_retrieval_weights: Default::default(),
            startup_authz: Default::default(),
            admin_token: "test-admin-token".to_string(),
            auth_token: Some("test-query-token".to_string()),
            device_flow: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            daemon_store: Arc::new(store),
            tantivy: None,
            instance_id: "test".to_string(),
            start_time: std::time::Instant::now(),
            active_reads: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            active_writes: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            shutdown_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mcp_sessions: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            drained: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            indexing_queue_depth: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            db_path,
            config_path: Some(config_path.clone()),
            scheduler_tx: None,
            webhook_allowed_repos: None,
            webhook_repo_branches: None,
            webhook_repo_urls: None,
            write_gate: None,
            job_queue: None,
            resolver: std::sync::Arc::new(|_host: &str| Ok(vec!["10.0.0.1".parse().unwrap()])),
            advertised_authority: None,
            auth_failure_limiter: None,
        });

        let app = Router::new()
            .route("/admin/api/repos", post(add_repo))
            .with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/repos")
                    .header("Authorization", "Bearer test-admin-token")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        r#"{"url":"https://github.com/example/internal","branch":"main"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // nw-654 follow-up: assert on the BODY, not just the status code. A
        // 400 alone doesn't prove the SSRF guard fired for the right reason —
        // a real-DNS failure (unrelated to the injected internal-IP resolver)
        // also produces a 400 with "rejected hostname: DNS resolution
        // failed...", which would satisfy a status-only assertion without
        // actually exercising the internal-address branch this test targets.
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("resolves to an internal address"),
            "expected the internal-address rejection reason, got: {body}"
        );
        // The guard must reject BEFORE persisting — an internal-resolving
        // hostname never makes it into the config.
        let cfg = nestweaver_engine::InstanceConfig::from_file(&config_path).unwrap();
        assert!(
            !cfg.repos
                .iter()
                .any(|repo| repo.url == "https://github.com/example/internal"),
            "a hostname resolving to an internal address must not be persisted"
        );
    }

    #[tokio::test]
    async fn remove_repo_finalizes_code_state_without_rebuilding_vault_search() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        let db_path = dir.path().join("test.lbug");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("main.js"),
            "function admin_delete_target() { return 1; }",
        )
        .unwrap();

        let repo_url = "https://example.com/admin-delete";
        nestweaver_engine::index_directory(&src, &db_path, "test", repo_url, "sha-1").unwrap();
        let repo_uid = nestweaver_schema::repo_uid("test", repo_url);
        let store = Arc::new(
            nestweaver_store::GraphStore::open_or_create(&db_path).expect("open test store"),
        );

        let pagerank_path = nestweaver_engine::sidecar_path(&db_path, ".pagerank.json");
        store.load_pagerank_cache(&pagerank_path).unwrap();
        let removed_symbol_uid = store
            .symbols_in_file("main.js")
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .uid;
        assert!(
            store
                .pagerank_scores()
                .unwrap()
                .contains_key(&removed_symbol_uid)
        );
        store.set_embedding_metadata("test-model", 2).unwrap();
        assert!(store.add_embedding(&removed_symbol_uid, vec![1.0, 0.0]));
        store.flush_embedding_index().unwrap();

        assert!(
            nestweaver_engine::load_manifest_cache_for_db(&store, &db_path)
                .unwrap()
                .contains_key(&repo_uid)
        );

        let filemeta_path = nestweaver_engine::sidecar_path(&db_path, ".filemeta.json");
        assert!(
            nestweaver_engine::load_filemeta_sidecar(&filemeta_path)
                .repos
                .contains_key(&repo_uid)
        );
        let parsed_cache_path = nestweaver_engine::sidecar_path(&db_path, ".parsed_cache.bin");
        let parsed_cache_before = std::fs::read(&parsed_cache_path).unwrap();

        let resolution_deps_path =
            nestweaver_engine::sidecar_path(&db_path, ".resolution_deps.bin");
        let mut deps = nestweaver_engine::resolution_cache::ResolutionDeps::default();
        deps.set_deps_for_repo(
            &repo_uid,
            "main.js",
            ["dependency.js".to_string()].into_iter().collect(),
        );
        deps.save(&resolution_deps_path).unwrap();

        let tantivy = Arc::new(
            nestweaver_store::TantivyIndex::open_or_create(&dir.path().join("tantivy")).unwrap(),
        );
        // Seed an unrelated vault document. Repo deletion changes no indexed
        // vault document kind, so the admin path must leave Tantivy untouched.
        tantivy
            .update_note(
                "note:stale-admin-delete",
                "admin_delete_target",
                "vault:test",
                &["admin_delete_target".to_string()],
                &[],
                &[],
                &[],
            )
            .unwrap();
        assert!(
            !tantivy
                .search("admin_delete_target", 10)
                .unwrap()
                .is_empty()
        );

        let generation_before = store.graph_generation();
        let state = Arc::new(AdminState {
            runtime_repo_configs: Default::default(),
            reload_enqueue_debt: Default::default(),
            runtime_retrieval_weights: Default::default(),
            startup_authz: Default::default(),
            admin_token: "test-admin-token".to_string(),
            auth_token: Some("test-query-token".to_string()),
            device_flow: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            daemon_store: Arc::clone(&store),
            tantivy: Some(Arc::clone(&tantivy)),
            instance_id: "test".to_string(),
            start_time: std::time::Instant::now(),
            active_reads: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            active_writes: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            shutdown_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mcp_sessions: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            drained: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            indexing_queue_depth: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            db_path: db_path.clone(),
            config_path: None,
            scheduler_tx: None,
            webhook_allowed_repos: None,
            webhook_repo_branches: None,
            webhook_repo_urls: None,
            write_gate: None,
            job_queue: None,
            resolver: crate::state::system_resolver(),
            advertised_authority: None,
            auth_failure_limiter: None,
        });
        let app = Router::new()
            .route("/admin/api/repos/{id}", delete(remove_repo))
            .with_state(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/repos/{repo_uid}"))
                    .header("Authorization", "Bearer test-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(
            store.graph_generation() > generation_before,
            "admin deletion must publish a new graph generation"
        );
        assert!(
            !nestweaver_engine::load_filemeta_sidecar(&filemeta_path)
                .repos
                .contains_key(&repo_uid),
            "admin deletion must remove the repo-scoped filemeta slice"
        );
        assert!(
            nestweaver_engine::resolution_cache::ResolutionDeps::load(&resolution_deps_path)
                .is_empty_for_repo(&repo_uid),
            "admin deletion must remove the repo-scoped resolution-deps slice"
        );
        assert_eq!(
            std::fs::read(&parsed_cache_path).unwrap(),
            parsed_cache_before,
            "the content-hash-keyed parsed cache is intentionally retained"
        );
        assert!(
            !pagerank_path.exists(),
            "admin deletion must remove the persisted PageRank cache"
        );
        assert!(
            !store
                .pagerank_scores()
                .unwrap()
                .contains_key(&removed_symbol_uid),
            "admin deletion must invalidate the live PageRank cache"
        );
        assert!(
            !tantivy
                .search("admin_delete_target", 10)
                .unwrap()
                .is_empty(),
            "code-only admin deletion must not rebuild unrelated vault search"
        );
        assert!(
            !nestweaver_engine::load_manifest_cache_for_db(&store, &db_path)
                .unwrap()
                .contains_key(&repo_uid),
            "admin deletion must remove the deleted repo manifest"
        );
        assert!(
            !store.has_embedding(&removed_symbol_uid),
            "admin deletion must remove the deleted symbol embedding"
        );
    }

    // ── Device flow ─────────────────────────────────────────────────────

    #[test]
    fn admin_remove_repo_late_failure_finalizes_committed_children() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let repo_uid = "repo:test:web-late-remove";
        let file_uid = nestweaver_schema::file_uid(repo_uid, "src/lib.rs");
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: repo_uid.to_string(),
                url: "https://example.test/web-late-remove".to_string(),
                indexed_sha: "sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: file_uid.clone(),
                path: "src/lib.rs".to_string(),
                repo_uid: repo_uid.to_string(),
                content_hash: "hash".to_string(),
            })
            .unwrap();

        let filemeta_path = nestweaver_engine::sidecar_path(&db_path, ".filemeta.json");
        let mut filemeta = nestweaver_engine::load_filemeta_sidecar(&filemeta_path);
        filemeta.repos.entry(repo_uid.to_string()).or_default();
        nestweaver_engine::save_filemeta_sidecar(&filemeta, &filemeta_path).unwrap();
        let deps_path = nestweaver_engine::sidecar_path(&db_path, ".resolution_deps.bin");
        let mut deps = nestweaver_engine::resolution_cache::ResolutionDeps::default();
        deps.set_deps_for_repo(
            repo_uid,
            "src/lib.rs",
            ["src/dep.rs".to_string()].into_iter().collect(),
        );
        deps.save(&deps_path).unwrap();

        let pagerank_path = nestweaver_engine::sidecar_path(&db_path, ".pagerank.json");
        store
            .compute_pagerank(0.85, 20, &nestweaver_store::GraphScope::code_only())
            .unwrap();
        store.save_pagerank_cache(&pagerank_path).unwrap();
        store.load_pagerank_cache(&pagerank_path).unwrap();
        let tantivy =
            nestweaver_store::TantivyIndex::open_or_create(&dir.path().join("tantivy")).unwrap();
        tantivy
            .update_note(
                "note:web-late-remove",
                "web_late_remove_search_sentinel",
                "vault:test",
                &["web_late_remove_search_sentinel".to_string()],
                &[],
                &[],
                &[],
            )
            .unwrap();
        let generation_before = store.graph_generation();

        let error = run_admin_remove_repo_with(
            &store,
            &db_path,
            repo_uid,
            |store, uid| {
                store.clear_repo_derived_nodes(uid).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("clear_derived failed: {e}"),
                    )
                })
            },
            |_store, _uid| {
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "injected repo-node failure".to_string(),
                ))
            },
        )
        .unwrap_err();

        assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            store.list_files_by_repo(repo_uid).unwrap().is_empty(),
            "precondition: the first delete transaction must have committed"
        );
        assert!(
            store.lookup_repo(repo_uid).unwrap().is_some(),
            "precondition: the injected late failure leaves the Repo row"
        );
        assert!(store.graph_generation() > generation_before);
        assert!(
            !nestweaver_engine::load_filemeta_sidecar(&filemeta_path)
                .repos
                .contains_key(repo_uid)
        );
        assert!(
            nestweaver_engine::resolution_cache::ResolutionDeps::load(&deps_path)
                .is_empty_for_repo(repo_uid)
        );
        assert!(!pagerank_path.exists());
        assert!(!store.pagerank_scores().unwrap().contains_key(&file_uid));
        assert!(
            !tantivy
                .search("web_late_remove_search_sentinel", 10)
                .unwrap()
                .is_empty(),
            "code-only deletion must not rebuild unrelated vault search documents"
        );
    }

    #[test]
    fn admin_remove_repo_preserves_real_mutation_and_reconciliation_failures() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let repo_uid = "repo:test:web-real-combined-error";
        store
            .insert_repo(&nestweaver_schema::Repo {
                uid: repo_uid.to_string(),
                url: "https://example.test/web-real-combined-error".to_string(),
                indexed_sha: "sha".to_string(),
                staleness_commits_behind: 0,
                instance_id: "test".to_string(),
                name: None,
                root_path: None,
            })
            .unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: nestweaver_schema::file_uid(repo_uid, "src/lib.rs"),
                path: "src/lib.rs".to_string(),
                repo_uid: repo_uid.to_string(),
                content_hash: "hash".to_string(),
            })
            .unwrap();
        let generation_path = nestweaver_engine::sidecar_path(&db_path, ".generation");
        std::fs::create_dir(&generation_path).unwrap();
        let generation_before = store.graph_generation();

        let error = run_admin_remove_repo_with(
            &store,
            &db_path,
            repo_uid,
            |store, uid| {
                store.clear_repo_derived_nodes(uid).map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("clear derived: {error}"),
                    )
                })
            },
            |_store, _uid| {
                Err((
                    StatusCode::CONFLICT,
                    "real committed admin mutation failure".to_string(),
                ))
            },
        )
        .unwrap_err();

        assert_eq!(error.0, StatusCode::CONFLICT);
        assert!(error.1.contains("real committed admin mutation failure"));
        assert!(error.1.contains("generation-persistence"));
        assert!(store.list_files_by_repo(repo_uid).unwrap().is_empty());
        assert!(store.lookup_repo(repo_uid).unwrap().is_some());
        assert!(store.graph_generation() > generation_before);
    }

    fn device_router(state: Arc<AdminState>) -> Router {
        Router::new().nest("/auth", crate::create_device_flow_router(state))
    }

    async fn post_json(
        app: &Router,
        uri: &str,
        token: Option<&str>,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Content-Type", "application/json");
        if let Some(t) = token {
            builder = builder.header("Authorization", format!("Bearer {t}"));
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[test]
    fn generate_user_code_is_eight_unambiguous_chars() {
        let code = generate_user_code();
        assert_eq!(code.len(), 8);
        assert!(
            code.bytes().all(|b| USER_CODE_ALPHABET.contains(&b)),
            "code {code} contains chars outside the alphabet"
        );
    }

    #[test]
    fn normalize_user_code_strips_separators_and_uppercases() {
        assert_eq!(normalize_user_code("wdjb-mjht"), "WDJBMJHT");
        assert_eq!(normalize_user_code(" ab cd "), "ABCD");
    }

    #[tokio::test]
    async fn device_flow_request_pending_approve_token() {
        let app = device_router(test_admin_state());

        // 1. Request a device code.
        let (status, auth) = post_json(&app, "/auth/device", None, "{}").await;
        assert_eq!(status, StatusCode::OK);
        let device_code = auth["device_code"].as_str().unwrap().to_string();
        let user_code = auth["user_code"].as_str().unwrap().to_string();
        assert_eq!(auth["expires_in"], 600);
        assert_eq!(auth["interval"], 5);
        assert_eq!(auth["verification_uri"], "");
        assert_eq!(auth["verification_uri_complete"], "");

        // 2. Polling before approval → authorization_pending.
        let (status, body) = post_json(
            &app,
            "/auth/token",
            None,
            &format!(r#"{{"device_code":"{device_code}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "authorization_pending");

        // 3. Admin approves the user code.
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            Some("test-admin-token"),
            &format!(r#"{{"user_code":"{user_code}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // 4. Polling after approval → access token (the org query token).
        let (status, body) = post_json(
            &app,
            "/auth/token",
            None,
            &format!(r#"{{"device_code":"{device_code}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["access_token"], "test-query-token");

        // 5. The grant is single-use: a second poll fails as expired.
        let (status, body) = post_json(
            &app,
            "/auth/token",
            None,
            &format!(r#"{{"device_code":"{device_code}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "expired_token");
    }

    #[tokio::test]
    async fn device_token_unknown_code_is_expired() {
        let app = device_router(test_admin_state());
        let (status, body) = post_json(
            &app,
            "/auth/token",
            None,
            r#"{"device_code":"does-not-exist"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "expired_token");
    }

    #[tokio::test]
    async fn device_token_after_expiry_is_expired() {
        let state = test_admin_state();
        // Insert a grant that already expired and was approved — pruning must
        // still treat it as expired.
        {
            let mut map = state.device_flow.write().await;
            map.insert(
                "expired-code".to_string(),
                PendingDevice {
                    client_key: "fixture-other".to_string(),
                    user_code: "ABCD1234".to_string(),
                    expires_at: std::time::Instant::now() - std::time::Duration::from_secs(1),
                    approved_token: Some("test-query-token".to_string()),
                },
            );
        }
        let app = device_router(state);
        let (status, body) = post_json(
            &app,
            "/auth/token",
            None,
            r#"{"device_code":"expired-code"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "expired_token");
    }

    #[tokio::test]
    async fn device_approve_requires_admin_token() {
        let app = device_router(test_admin_state());
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            None,
            r#"{"user_code":"ABCD1234"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn device_approve_unknown_code_is_not_found() {
        let app = device_router(test_admin_state());
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            Some("test-admin-token"),
            r#"{"user_code":"NOSUCHCODE"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn device_approve_expired_grant_is_not_found_with_valid_admin_auth() {
        let state = test_admin_state();
        state.device_flow.write().await.insert(
            "expired-device".to_string(),
            PendingDevice {
                client_key: "fixture-other".to_string(),
                user_code: "EXPIRED1".to_string(),
                expires_at: std::time::Instant::now() - std::time::Duration::from_secs(1),
                approved_token: None,
            },
        );
        let app = device_router(state.clone());
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            Some("test-admin-token"),
            r#"{"user_code":"EXPIRED1"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(state.device_flow.read().await.is_empty());
        let (status, body) = post_json(
            &app,
            "/auth/token",
            None,
            r#"{"device_code":"expired-device"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "expired_token");
    }

    #[test]
    fn auth_rate_limit_key_masks_ipv6_to_slash_64() {
        use std::net::IpAddr;
        let key = |s: &str| auth_peer_key(s.parse::<IpAddr>().unwrap());
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2::ffff"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("::ffff:1.2.3.4"), key("1.2.3.4"));
        assert_eq!(key("1.2.3.4"), "ip:1.2.3.4");
        let limiter = AuthRateLimiter::new(60, 4096);
        for n in 0..5000u32 {
            let addr = std::net::Ipv6Addr::from(
                (u128::from(0x2001_0db8_0001_0002u64) << 64) | u128::from(n),
            );
            limiter.check(&auth_peer_key(addr.into()));
        }
        assert_eq!(limiter.tracked_keys(), 1);
        assert!(limiter.check(&key("2001:db8:1:3::1")));
    }

    #[tokio::test]
    async fn pending_grant_cap_spans_listeners_and_preserves_other_clients() {
        let state = test_admin_state();
        let first = device_router(state.clone());
        let second = device_router(state.clone());
        for index in 0..100 {
            let app = if index % 2 == 0 { &first } else { &second };
            let (status, _) = post_json(app, "/auth/device", None, "{}").await;
            assert_eq!(status, StatusCode::OK);
        }
        assert_eq!(state.device_flow.read().await.len(), MAX_PENDING_PER_CLIENT);
        let request = Request::builder()
            .method("POST")
            .uri("/auth/device")
            .header("x-forwarded-for", "192.0.2.99")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(
            second.oneshot(request).await.unwrap().status(),
            StatusCode::OK
        );
        let map = state.device_flow.read().await;
        assert_eq!(
            map.values()
                .filter(|grant| grant.client_key == "global")
                .count(),
            MAX_PENDING_PER_CLIENT
        );
        assert_eq!(
            map.values()
                .filter(|grant| grant.client_key == "xff:192.0.2.99")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn device_authorize_rejects_past_capacity() {
        let state = test_admin_state();
        // Fill the pending map to capacity with non-expired grants.
        {
            let mut map = state.device_flow.write().await;
            for i in 0..MAX_PENDING_DEVICES {
                map.insert(
                    format!("code-{i}"),
                    PendingDevice {
                        client_key: format!("fixture-{i}"),
                        user_code: format!("USERCODE{i}"),
                        expires_at: std::time::Instant::now()
                            + std::time::Duration::from_secs(DEVICE_CODE_TTL_SECS),
                        approved_token: None,
                    },
                );
            }
        }
        let app = device_router(state.clone());
        let (status, _) = post_json(&app, "/auth/device", None, "{}").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        // The map must not have grown past the cap.
        assert_eq!(state.device_flow.read().await.len(), MAX_PENDING_DEVICES);
    }

    #[tokio::test]
    async fn device_approve_rejected_when_no_query_token_configured() {
        let state = admin_state_with_auth(None);
        // Seed a pending grant so the failure is the missing token, not a miss.
        {
            let mut map = state.device_flow.write().await;
            map.insert(
                "dev-code".to_string(),
                PendingDevice {
                    client_key: "fixture-other".to_string(),
                    user_code: "ABCD2345".to_string(),
                    expires_at: std::time::Instant::now()
                        + std::time::Duration::from_secs(DEVICE_CODE_TTL_SECS),
                    approved_token: None,
                },
            );
        }
        let app = device_router(state.clone());
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            Some("test-admin-token"),
            r#"{"user_code":"ABCD2345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // The grant must remain unapproved (no empty token granted).
        let map = state.device_flow.read().await;
        assert!(map.get("dev-code").unwrap().approved_token.is_none());
    }

    #[tokio::test]
    async fn device_approve_empty_string_token_also_rejected() {
        // A configured-but-empty token is as unusable as None; reject it too.
        let state = admin_state_with_auth(Some(String::new()));
        {
            let mut map = state.device_flow.write().await;
            map.insert(
                "dev-code".to_string(),
                PendingDevice {
                    client_key: "fixture-other".to_string(),
                    user_code: "ABCD2345".to_string(),
                    expires_at: std::time::Instant::now()
                        + std::time::Duration::from_secs(DEVICE_CODE_TTL_SECS),
                    approved_token: None,
                },
            );
        }
        let app = device_router(state);
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            Some("test-admin-token"),
            r#"{"user_code":"ABCD2345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[test]
    fn generate_user_code_is_unbiased_and_within_alphabet() {
        // Sample many codes: every byte must be in the alphabet, and across a
        // large sample every alphabet symbol should appear (a biased mapping
        // would still stay in-alphabet, so the spread check guards the sampler).
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2000 {
            let code = generate_user_code();
            assert_eq!(code.len(), USER_CODE_LEN);
            for b in code.bytes() {
                assert!(
                    USER_CODE_ALPHABET.contains(&b),
                    "byte {b} outside the user-code alphabet"
                );
                seen.insert(b);
            }
        }
        assert_eq!(
            seen.len(),
            USER_CODE_ALPHABET.len(),
            "some alphabet symbols never appeared — distribution looks skewed"
        );
    }

    #[test]
    fn generate_unique_user_code_avoids_collisions() {
        let mut map = std::collections::HashMap::new();
        for i in 0..256 {
            let code = generate_unique_user_code(&map)
                .expect("should always find a unique code at this size");
            map.insert(
                format!("device-{i}"),
                PendingDevice {
                    client_key: "fixture-other".to_string(),
                    user_code: code,
                    expires_at: std::time::Instant::now()
                        + std::time::Duration::from_secs(DEVICE_CODE_TTL_SECS),
                    approved_token: None,
                },
            );
        }
        let distinct: std::collections::HashSet<String> = map
            .values()
            .map(|p| normalize_user_code(&p.user_code))
            .collect();
        assert_eq!(distinct.len(), map.len());
    }

    #[tokio::test]
    async fn device_approve_ambiguous_user_code_is_conflict() {
        // Two pending grants sharing a code (an invariant break) must not be
        // silently approved — the handler reports a conflict.
        let state = test_admin_state();
        {
            let mut map = state.device_flow.write().await;
            for code in ["dev-a", "dev-b"] {
                map.insert(
                    code.to_string(),
                    PendingDevice {
                        client_key: format!("fixture-{code}"),
                        user_code: "DUPCODE9".to_string(),
                        expires_at: std::time::Instant::now()
                            + std::time::Duration::from_secs(DEVICE_CODE_TTL_SECS),
                        approved_token: None,
                    },
                );
            }
        }
        let app = device_router(state);
        let (status, _) = post_json(
            &app,
            "/auth/device/approve",
            Some("test-admin-token"),
            r#"{"user_code":"DUPCODE9"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[test]
    fn auth_rate_limiter_throttles_and_stays_bounded() {
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        // Frozen clock so refill is deterministic.
        let start = Instant::now();
        thread_local! {
            static NOW: Cell<Option<Instant>> = const { Cell::new(None) };
        }
        NOW.with(|n| n.set(Some(start)));
        let clock = Arc::new(|| NOW.with(|n| n.get().unwrap()));

        let limiter = AuthRateLimiter::new_with_clock(3, 2, clock);

        // Same key: first 3 allowed, 4th rejected (bucket empty, clock frozen).
        assert!(limiter.check("ip:1.2.3.4"));
        assert!(limiter.check("ip:1.2.3.4"));
        assert!(limiter.check("ip:1.2.3.4"));
        assert!(!limiter.check("ip:1.2.3.4"));

        // After enough time the bucket refills.
        NOW.with(|n| n.set(Some(start + Duration::from_secs(60))));
        assert!(limiter.check("ip:1.2.3.4"));

        // Key-cap bound: with two saturated keys, a third distinct key is
        // rejected rather than growing the map without bound.
        let bounded = AuthRateLimiter::new(3, 2);
        for key in ["ip:a", "ip:b"] {
            assert!(bounded.check(key));
            assert!(bounded.check(key));
            assert!(bounded.check(key)); // drains each bucket
        }
        assert!(!bounded.check("ip:c"));
    }

    #[test]
    fn verification_base_rejects_non_http_schemes_and_hostile_hosts() {
        // nw-884: attacker-controlled X-Forwarded-Proto / Host must never be
        // echoed into a verification URI the client will open.
        let mk = |host: Option<&str>, proto: Option<&str>| {
            let mut h = axum::http::HeaderMap::new();
            if let Some(v) = host {
                h.insert("host", v.parse().unwrap());
            }
            if let Some(v) = proto {
                h.insert("x-forwarded-proto", v.parse().unwrap());
            }
            verification_base(
                &h,
                &axum::http::Uri::from_static("/auth/device"),
                Some("nw.bound:9379"),
            )
        };
        assert_eq!(
            mk(Some("nw.example:9378"), Some("https")),
            "https://nw.example:9378"
        );
        assert_eq!(
            mk(Some("nw.example"), Some("HTTPS, http")),
            "https://nw.example"
        );
        assert_eq!(
            mk(Some("127.0.0.1"), Some("javascript")),
            "http://127.0.0.1"
        );
        assert_eq!(mk(Some("127.0.0.1"), Some("file")), "http://127.0.0.1");
        assert_eq!(mk(Some("[::1]:9378"), None), "http://[::1]:9378");
        // Invalid or missing Host falls back to the daemon's own address,
        // never to an echoed value and not to loopback.
        for bad in [
            "evil.test/x?y@z",
            "user@evil.test",
            ":",
            "a:b:c",
            "[[",
            "host:notaport",
            "-",
            "h:99999",
            "host:",
            "[::1",
            "a b",
        ] {
            assert_eq!(
                mk(Some(bad), Some("https")),
                "https://nw.bound:9379",
                "{bad}"
            );
        }
        assert_eq!(mk(None, None), "http://nw.bound:9379");
    }

    #[test]
    fn verification_base_uses_the_request_uri_authority_for_http2() {
        // HTTP/2 has no Host header; the authority is on the request URI.
        let h = axum::http::HeaderMap::new();
        let uri: axum::http::Uri = "https://nw.example:9379/auth/device".parse().unwrap();
        assert_eq!(
            verification_base(&h, &uri, Some("nw.bound:9379")),
            "http://nw.example:9379"
        );
    }
}
