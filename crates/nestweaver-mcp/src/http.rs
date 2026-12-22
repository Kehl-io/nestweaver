//! MCP-over-HTTP endpoint.
//!
//! Provides a minimal axum HTTP server that accepts `POST /mcp` with
//! JSON-RPC 2.0 bodies.  Handles `initialize`, `tools/list`, and
//! `tools/call` — the latter delegates to the same `tools::dispatch`
//! function used by the stdio server.
//! HTTP accepts one JSON-RPC request per POST. Batch arrays are intentionally
//! unsupported and return `-32600` rather than being partially dispatched.
//!
//! Sessions are bound to the authenticated token fingerprint and role, with
//! limits of 128 per principal and 4,096 total (including administrators).
//! Anonymous listeners share one namespace. Unknown, expired and wrong-owner
//! IDs return HTTP 404 and require re-initialization; sessionless POST clients
//! remain supported. Owners can reclaim capacity with `DELETE /mcp` and their
//! `Mcp-Session-Id`; deletion never aborts an already-admitted mutation.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::{
    Json, Router,
    extract::{ConnectInfo, State},
    response::{IntoResponse, Response},
    routing::post,
};
use dashmap::DashMap;
use nestweaver_store::{GraphStore, TantivyIndex};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::protocol::{PROTOCOL_VERSION, error_code};
use crate::tools;

/// Declares the mutating-tool table once and projects it into the two shapes
/// the codebase needs: the flat name list every gate already consults, and the
/// per-tool MCP annotation classification the `tools/list` catalogue derives
/// `destructiveHint`/`idempotentHint` from.
///
/// A macro rather than two consts because nw-293 was caused by exactly this
/// shape of restatement: `MUTATING_TOOLS` existed and was authoritative, but
/// nothing projected it, so the wire had no idea which tools mutate. A second
/// hand-written classification list would have re-opened the same gap the
/// moment a seventh mutator arrived. Here it cannot: adding a name to this
/// invocation requires classifying it in the same line.
macro_rules! mutating_tools {
    ($($(#[$meta:meta])* ($name:literal, $destructive:literal, $idempotent:literal)),* $(,)?) => {
        /// Tools that mutate server state and therefore require admin-level auth.
        /// Query tokens may only invoke read-only tools; mutating operations require
        /// the admin token when auth is configured.
        ///
        /// This is the SINGLE canonical list of mutating MCP tool names. Both the
        /// HTTP/MCP gate (this module) and the daemon's gRPC gate
        /// (`nestweaver-daemon`) reference this const, so a new mutating tool cannot be
        /// added to one surface's gate while silently leaving the other open.
        pub const MUTATING_TOOLS: &[&str] = &[$($name),*];

        /// `(name, destructiveHint, idempotentHint)` for every mutating tool,
        /// in MCP `ToolAnnotations` terms. Projected from the same invocation
        /// as [`MUTATING_TOOLS`], so the two can never disagree about
        /// membership.
        pub const MUTATING_TOOL_HINTS: &[(&str, bool, bool)] =
            &[$(($name, $destructive, $idempotent)),*];
    };
}

mutating_tools![
    // Additive: it indexes content that was not in the graph. Idempotent by
    // its own description — "re-indexing an existing source overwrites the
    // previous index", so a repeat lands on the same state.
    ("brain_add_source", false, true),
    // "Removal is permanent." Idempotent because the tool documents re-running
    // as the recovery path: "re-run only to retry the bookkeeping" — a second
    // call against an already-removed target reports `committed: false` and
    // changes nothing further.
    ("brain_remove_source", true, true),
    // Destructive because `apply: true` MOVES files the CALLER did not name,
    // out of the paths they were at. Annotations are per-tool and cannot vary
    // by argument, so the hint must describe the worst case, not the dry-run
    // default. Non-idempotent because promotion follows a tier path
    // (log -> idea -> project): re-running after an apply can promote the same
    // note again.
    ("brain_memory_consolidate", true, false),
    // Writes exactly the one `(uid, key)` the caller named, to the value the
    // caller supplied. Nothing the caller did not name is touched, and the
    // same call twice leaves the same value.
    ("set_extension", false, true),
    // nw-281/nw-462. DESTRUCTIVE: it removes a property the caller may not be
    // able to reconstruct, which `set_extension` (a pure overwrite of a named
    // key) is not. IDEMPOTENT: removing an already-absent key reports
    // `removed: false` and leaves the sidecar unchanged, so a second call lands
    // on the same state.
    ("unset_extension", true, true),
    // "Cannot undo — removed sources must be re-indexed." Idempotent for the
    // same documented reason as `brain_remove_source`: a second run finds
    // nothing further to prune.
    ("prune_stale", true, true),
    // Rewrites the embedding artifact through the daemon's write gate. A
    // read-only endpoint must neither advertise nor dispatch it. NOT
    // destructive: it reclaims only vectors that are already unreachable, so
    // no live data is lost; a second run reclaims zero.
    ("compact_embeddings", false, true),
];

/// `(destructiveHint, idempotentHint)` for `name`, or `None` when the tool is
/// not a mutator. The single lookup both the catalogue decorator and its test
/// use, so neither can restate the table.
#[must_use]
pub fn mutating_tool_hints(name: &str) -> Option<(bool, bool)> {
    MUTATING_TOOL_HINTS
        .iter()
        .find(|(tool, _, _)| *tool == name)
        .map(|(_, destructive, idempotent)| (*destructive, *idempotent))
}

const SERVER_NAME: &str = "nestweaver-brain";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a session can be idle before the sweeper removes it.
const SESSION_TTL_SECS: u64 = 3600; // 1 hour

/// How long a rate-limit bucket can be idle before the sweeper evicts it.
/// A bucket that has not been touched for this long has fully refilled and is
/// therefore indistinguishable from a fresh one, so evicting it loses no state.
/// This bounds the growth of [`HttpRateLimiter::buckets`], which would
/// otherwise retain one entry for every distinct client key ever observed.
const BUCKET_TTL_SECS: u64 = 600; // 10 minutes

/// How often the background sweeper runs.
const SWEEP_INTERVAL_SECS: u64 = 300; // 5 minutes

/// Default per-tool timeout for MCP HTTP requests.
const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 30;

/// Hard cap on graph traversal depth parameters.
const MAX_DEPTH: u64 = 15;

/// Hard cap on result count parameters (limit / max_results).
const MAX_RESULTS: u64 = 5_000;

/// Requests allowed per session per minute before rate limiting kicks in.
const RATE_LIMIT_PER_MIN: u64 = 120;

/// Failed-authentication attempts allowed per peer per minute (nw-1107). Smaller
/// than [`RATE_LIMIT_PER_MIN`] so a stream of wrong tokens is throttled well
/// before it could matter, while a legitimate client behind the same address
/// still has headroom for a mistyped token or two. The budget and its bounded
/// limiter are shared with every other server listener (nw-oy9s).
#[cfg(test)]
const AUTH_FAILURE_LIMIT_PER_MIN: u64 = nestweaver_schema::http_auth::AUTH_FAILURE_LIMIT_PER_MIN;

/// Seconds a client should wait when a window-based limit (the per-session
/// count) refuses a request.
const RATE_LIMIT_WINDOW_SECS: u64 = 60;

/// Maximum live MCP sessions, including administrators. Capacity is separate
/// from request-rate limiting: an administrator may issue requests without a
/// rate cap, but cannot exhaust the session registry. Anonymous clients share
/// one explicit principal namespace, including listeners without peer metadata.
const MAX_SESSIONS: usize = 4_096;
const MAX_SESSIONS_PER_PRINCIPAL: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionPrincipal(String);

impl SessionPrincipal {
    fn authenticated(bearer: Option<&str>, admin: bool, auth_enabled: bool) -> Self {
        if !auth_enabled {
            // Unverified Authorization headers cannot mint principal budgets.
            return Self("anonymous".into());
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(bearer.unwrap_or_default().as_bytes());
        let fingerprint: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Self(format!(
            "{}:{fingerprint}",
            if admin { "admin" } else { "query" }
        ))
    }

    fn cancellation_prefix(&self, session: &str) -> String {
        format!("{}:{session}:", self.0)
    }
}

/// Per-client MCP session metadata. Raw bearer tokens are never retained.
#[derive(Debug, Clone)]
pub struct McpSession {
    pub id: String,
    principal: SessionPrincipal,
    active_requests: usize,
    pub created_at: Instant,
    pub last_active: Instant,
    pub request_count: u64,
    pub rate_window_start: Instant,
}

/// Bounded registry whose membership changes are serialized together. A
/// separate len/check/insert over DashMap shards cannot enforce either cap.
/// The public handle is shared with the daemon sweeper, not a writable map.
pub struct McpSessions {
    entries: Mutex<HashMap<String, McpSession>>,
    max_sessions: usize,
    max_per_principal: usize,
}

impl McpSessions {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_sessions: MAX_SESSIONS,
            max_per_principal: MAX_SESSIONS_PER_PRINCIPAL,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn retain_live(entries: &mut HashMap<String, McpSession>, now: Instant) {
        entries.retain(|_, session| {
            session.active_requests != 0
                || now.saturating_duration_since(session.last_active)
                    < Duration::from_secs(SESSION_TTL_SECS)
        });
    }

    fn sweep_idle(&self, now: Instant, gauge: &AtomicU32) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Self::retain_live(&mut entries, now);
        gauge.store(entries.len() as u32, Ordering::Relaxed);
    }

    fn initialize(&self, principal: SessionPrincipal, gauge: &AtomicU32) -> Option<String> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        // Reclaim idle capacity even if the five-minute sweeper has not run.
        Self::retain_live(&mut entries, now);
        gauge.store(entries.len() as u32, Ordering::Relaxed);
        if entries.len() >= self.max_sessions
            || entries
                .values()
                .filter(|s| s.principal == principal)
                .count()
                >= self.max_per_principal
        {
            return None;
        }
        let mut id = Uuid::new_v4().to_string();
        while entries.contains_key(&id) {
            id = Uuid::new_v4().to_string();
        }
        entries.insert(
            id.clone(),
            McpSession {
                id: id.clone(),
                principal,
                active_requests: 0,
                created_at: now,
                last_active: now,
                request_count: 1,
                rate_window_start: now,
            },
        );
        gauge.store(entries.len() as u32, Ordering::Relaxed);
        Some(id)
    }

    fn admit(
        self: &Arc<Self>,
        id: &str,
        principal: &SessionPrincipal,
        gauge: &AtomicU32,
    ) -> Option<SessionRequest> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Self::retain_live(&mut entries, now);
        gauge.store(entries.len() as u32, Ordering::Relaxed);
        let session = entries.get_mut(id)?;
        if session.principal != *principal {
            return None;
        }
        session.active_requests += 1;
        session.last_active = now;
        Some(SessionRequest {
            _inner: Arc::new(ActiveSessionRequest {
                sessions: Arc::clone(self),
                id: id.to_owned(),
            }),
        })
    }

    fn close(&self, id: &str, principal: &SessionPrincipal, gauge: &AtomicU32) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Self::retain_live(&mut entries, Instant::now());
        let owned = entries.get(id).is_some_and(|s| s.principal == *principal);
        if owned {
            // Membership removal only. Already-admitted dispatch/mutation
            // workers retain their own ownership and are never aborted here.
            entries.remove(id);
        }
        gauge.store(entries.len() as u32, Ordering::Relaxed);
        owned
    }

    #[cfg(test)]
    fn insert(&self, id: String, session: McpSession) {
        self.entries.lock().unwrap().insert(id, session);
    }

    #[cfg(test)]
    fn get(&self, id: &str) -> Option<McpSession> {
        self.entries.lock().unwrap().get(id).cloned()
    }
}

/// Retain session liveness across an async request, without holding the
/// registry mutex during dispatch. Idle expiry must not evict an active call.
#[derive(Clone)]
struct SessionRequest {
    _inner: Arc<ActiveSessionRequest>,
}

struct ActiveSessionRequest {
    sessions: Arc<McpSessions>,
    id: String,
}

impl Drop for ActiveSessionRequest {
    fn drop(&mut self) {
        let mut entries = self
            .sessions
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(session) = entries.get_mut(&self.id) {
            session.active_requests = session.active_requests.saturating_sub(1);
            session.last_active = Instant::now();
        }
    }
}

#[derive(Debug)]
struct HttpTokenBucket {
    tokens: f64,
    last_refill: Instant,
}

/// Simple per-client token bucket for stateless MCP-over-HTTP requests.
pub struct HttpRateLimiter {
    buckets: DashMap<String, HttpTokenBucket>,
    capacity: f64,
    refill_per_sec: f64,
    /// Source of the current time. Injectable so tests can freeze the clock
    /// and exercise refill behavior deterministically; production uses
    /// `Instant::now`.
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl std::fmt::Debug for HttpRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRateLimiter")
            .field("buckets", &self.buckets)
            .field("capacity", &self.capacity)
            .field("refill_per_sec", &self.refill_per_sec)
            .finish_non_exhaustive()
    }
}

impl HttpRateLimiter {
    fn new(requests_per_min: u64) -> Self {
        Self::new_with_clock(requests_per_min, Arc::new(Instant::now))
    }

    fn new_with_clock(
        requests_per_min: u64,
        clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        Self {
            buckets: DashMap::new(),
            capacity: requests_per_min as f64,
            refill_per_sec: requests_per_min as f64 / 60.0,
            clock,
        }
    }

    #[cfg(test)]
    fn check(&self, client_key: &str) -> bool {
        self.try_acquire(client_key).is_ok()
    }

    /// Take one token for `client_key`. On refusal returns the whole seconds
    /// (at least 1) until a token is available, for a `Retry-After` header.
    fn try_acquire(&self, client_key: &str) -> Result<(), u64> {
        let now = (self.clock)();
        let mut bucket = self
            .buckets
            .entry(client_key.to_string())
            .or_insert_with(|| HttpTokenBucket {
                tokens: self.capacity,
                last_refill: now,
            });

        let elapsed_secs = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed_secs * self.refill_per_sec).min(self.capacity);
        bucket.last_refill = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let wait = (1.0 - bucket.tokens) / self.refill_per_sec;
            Err((wait.ceil() as u64).max(1))
        }
    }

    /// Evict buckets whose last activity (`last_refill`) is older than `ttl`
    /// relative to `now`. Pure over its inputs so it can be unit-tested with a
    /// frozen clock; the background sweeper supplies `(self.clock)()` for `now`.
    /// Returns the number of buckets removed.
    fn sweep_idle_buckets(&self, now: Instant, ttl: Duration) -> usize {
        let before = self.buckets.len();
        self.buckets
            .retain(|_key, bucket| now.duration_since(bucket.last_refill) < ttl);
        before - self.buckets.len()
    }
}

/// Daemon diagnostic hook; identity is resolved by HTTP authentication, never
/// accepted from tool arguments. Standalone MCP keeps its ordinary dispatcher.
pub type BrainStatusProvider = Arc<
    dyn Fn(
            Value,
            nestweaver_engine::authz::Identity,
            nestweaver_schema::ToolDeliveryProfile,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send>>
        + Send
        + Sync,
>;

/// Shared state for the MCP HTTP handler.
///
/// Holds references to the graph store and search index so `tools/call`
/// can dispatch through the same path as the stdio server.
pub struct McpHttpState {
    pub lite: bool,
    /// Daemon-owned status RPC provider. Never selected through tool arguments.
    pub brain_status_provider: Option<BrainStatusProvider>,
    pub store: Arc<GraphStore>,
    pub tantivy: Option<Arc<TantivyIndex>>,
    pub db_path: PathBuf,
    pub instance_cfg: Option<Arc<nestweaver_engine::InstanceConfig>>,
    pub runtime_retrieval_weights: nestweaver_engine::config::RuntimeRetrievalWeights,
    pub sessions: Arc<McpSessions>,
    /// Cancellation keys include both established session and authenticated
    /// role; equal request IDs in different clients cannot cancel each other.
    in_flight: Arc<DashMap<String, crate::session::CancelFlag>>,
    /// Live count of active MCP sessions, republished from `sessions.len()` on
    /// each insert and after each sweep. Shared with the daemon so the admin
    /// dashboard and the `MCP_SESSIONS` Prometheus gauge can read a connection
    /// count without depending on this crate's `DashMap`/`McpSession` types.
    pub mcp_session_gauge: Arc<AtomicU32>,
    /// Whether the daemon is running in server mode. Threaded into the tool
    /// dispatch thread-local so server-only code paths (e.g. `read_symbols`
    /// reading content via `git show` from blobless bare clones, `brain_status`
    /// reporting) behave correctly over HTTP, matching the gRPC handler.
    pub server_mode: bool,
    /// Whether the daemon serves a read-only snapshot replica. When true, the
    /// `tools/call` handler rejects every mutating tool before dispatch
    /// (regardless of auth/admin) — the MCP-HTTP counterpart to the gRPC
    /// `ReadOnlyGuard` chokepoint. A replica opens its store read-only, so a
    /// mutating tool would otherwise fail mid-stream at the storage layer.
    pub read_only: bool,
    /// Optional bearer token for MCP-over-HTTP authentication. When set,
    /// requests must include `Authorization: Bearer <token>` or receive 401.
    pub auth_token: Option<String>,
    /// Optional admin bearer token. When query auth is enabled, this token is
    /// also accepted so MCP and gRPC query auth share the same semantics.
    pub admin_token: Option<String>,
    /// Per-repo authorization policy (Blast Radius R9/R9b). Built from the
    /// instance config's `[authz]` section; absent config yields a *disabled*
    /// source that resolves every identity to [`VisibleRepos::All`], so
    /// blast-radius redaction is a no-op and behavior is unchanged unless an
    /// operator configures repo-scoping.
    pub permission_source: Arc<dyn nestweaver_engine::authz::PermissionSource>,
    pub client_rate_limiter: Arc<HttpRateLimiter>,
    /// Per-peer budget for requests whose bearer token failed authentication
    /// (nw-1107). Server mode only; failures never touch `client_rate_limiter`.
    /// Keyed by the peer's /64 (IPv6) or canonical IPv4 address and bounded in
    /// the number of keys; the daemon shares this one instance with
    /// `/admin/api`, `/metrics` and gRPC (nw-oy9s).
    pub auth_failure_limiter: Arc<nestweaver_schema::http_auth::AuthRateLimiter>,
    /// Per-tool-call deadline ([`DEFAULT_TOOL_TIMEOUT_SECS`] unless a test
    /// shortens it). Per-state so a test seam cannot affect other tests.
    pub tool_timeout: Duration,
    /// Test seam: block the dispatch thread this long before running the tool,
    /// so a test can drive the timeout arm deterministically.
    #[cfg(test)]
    test_dispatch_delay: Option<Duration>,
    /// Test-only barrier for proving retained worker lifetime after an HTTP
    /// timeout/disconnect, without inferring progress from a timed sleep.
    #[cfg(test)]
    test_dispatch_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Lazily-loaded embedding model for semantic search, shared with the
    /// daemon's gRPC path. Populated by a background task when the `embed`
    /// feature is enabled.
    pub embed_model: Arc<tokio::sync::RwLock<Option<Arc<dyn nestweaver_engine::EmbedQueryFn>>>>,
    /// Optional runtime snapshot provider. Daemon mode installs this so model
    /// reads are atomic with readiness publication; standalone MCP retains the
    /// mutable lock above for backward compatibility.
    pub embed_model_provider: Option<Arc<dyn nestweaver_engine::EmbedModelProvider>>,
    /// Supplies the CURRENT full-text index, overriding [`Self::tantivy`] when
    /// set.
    ///
    /// `tantivy` is captured when this state is built, which for the daemon is
    /// once, at boot. A daemon that could not open its Tantivy sidecar then —
    /// locked by another process, or not yet created — froze `None` into this
    /// field and served substring-fallback search over `/mcp` for the rest of
    /// its life, even after the sidecar was repaired. The provider is the same
    /// indirection `embed_model_provider` already uses, for the same reason.
    /// `None` keeps the plain captured handle, which is right for callers
    /// whose index genuinely cannot change.
    pub search_index_provider: Option<Arc<dyn nestweaver_engine::SearchIndexProvider>>,
    /// Daemon-side federation coordinator, built once from the instance
    /// config's `[[upstream]]` entries. `None` for the common single-node case
    /// (no upstreams configured) — the `/mcp` boundary then stamps the honest
    /// single-node provenance. Present only under the `daemon` feature.
    #[cfg(feature = "daemon")]
    pub federation: Option<Arc<crate::federation::FederationState>>,
}

struct HttpInFlight {
    entries: Arc<DashMap<String, crate::session::CancelFlag>>,
    key: String,
    flag: crate::session::CancelFlag,
    cancel_on_drop: bool,
}
impl Drop for HttpInFlight {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.flag.store(true, Ordering::Release);
        }
        self.entries.remove(&self.key);
    }
}

/// Build the per-repo permission source from the instance config's `[authz]`
/// section. An absent config (or absent `[authz]`) yields a *disabled*
/// [`StaticConfigPermissionSource`] (empty rules) that resolves every identity
/// to [`VisibleRepos::All`] — redaction becomes a no-op, so behavior is
/// unchanged unless repo-scoping is configured.
fn build_permission_source(
    instance_cfg: &Option<Arc<nestweaver_engine::InstanceConfig>>,
) -> Arc<dyn nestweaver_engine::authz::PermissionSource> {
    match instance_cfg.as_ref().and_then(|c| c.authz.as_ref()) {
        Some(authz) => Arc::new(authz.build_permission_source()),
        None => Arc::new(nestweaver_engine::authz::StaticConfigPermissionSource::new(
            std::collections::HashMap::new(),
        )),
    }
}

/// Map a validated bearer to an authorization [`Identity`]. The admin token →
/// [`Identity::Admin`]; the query token value → [`Identity::Token`] keyed on
/// that value; no/unrecognized bearer → [`Identity::Anonymous`]. Comparisons are
/// constant-time, matching the bearer-validation path. When auth is unconfigured
/// (`admin_token`/`query_token` both `None`) every request resolves to
/// `Anonymous`, but the disabled permission source still returns `All`, so this
/// has no effect on visibility.
fn resolve_identity(
    provided_bearer: Option<&str>,
    admin_token: Option<&str>,
    query_token: Option<&str>,
) -> nestweaver_engine::authz::Identity {
    use nestweaver_engine::authz::Identity;
    use subtle::ConstantTimeEq;
    let Some(bearer) = provided_bearer else {
        return Identity::Anonymous;
    };
    if let Some(admin) = admin_token
        && bool::from(bearer.as_bytes().ct_eq(admin.as_bytes()))
    {
        return Identity::Admin;
    }
    if let Some(query) = query_token
        && bool::from(bearer.as_bytes().ct_eq(query.as_bytes()))
    {
        return Identity::Token(bearer.to_string());
    }
    Identity::Anonymous
}

impl McpHttpState {
    /// Create a new state with an empty session registry and no auth.
    pub fn new(
        lite: bool,
        store: Arc<GraphStore>,
        tantivy: Option<Arc<TantivyIndex>>,
        db_path: PathBuf,
        instance_cfg: Option<Arc<nestweaver_engine::InstanceConfig>>,
        server_mode: bool,
    ) -> Self {
        let permission_source = build_permission_source(&instance_cfg);
        Self {
            lite,
            store,
            tantivy,
            db_path,
            instance_cfg,
            runtime_retrieval_weights: Default::default(),
            sessions: Arc::new(McpSessions::new()),
            in_flight: Arc::new(DashMap::new()),
            mcp_session_gauge: Arc::new(AtomicU32::new(0)),
            server_mode,
            read_only: false,
            auth_token: None,
            admin_token: None,
            permission_source,
            client_rate_limiter: Arc::new(HttpRateLimiter::new(RATE_LIMIT_PER_MIN)),
            auth_failure_limiter: Arc::new(
                nestweaver_schema::http_auth::AuthRateLimiter::for_auth_failures(),
            ),
            tool_timeout: Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SECS),
            #[cfg(test)]
            test_dispatch_delay: None,
            #[cfg(test)]
            test_dispatch_hook: None,
            embed_model: Arc::new(tokio::sync::RwLock::new(None)),
            brain_status_provider: None,
            embed_model_provider: None,
            search_index_provider: None,
            #[cfg(feature = "daemon")]
            federation: None,
        }
    }

    /// Create a new state with bearer token authentication enabled.
    #[allow(clippy::too_many_arguments)]
    pub fn with_auth(
        lite: bool,
        store: Arc<GraphStore>,
        tantivy: Option<Arc<TantivyIndex>>,
        db_path: PathBuf,
        instance_cfg: Option<Arc<nestweaver_engine::InstanceConfig>>,
        server_mode: bool,
        auth_token: String,
        admin_token: Option<String>,
    ) -> Self {
        let permission_source = build_permission_source(&instance_cfg);
        Self {
            lite,
            store,
            tantivy,
            db_path,
            instance_cfg,
            runtime_retrieval_weights: Default::default(),
            sessions: Arc::new(McpSessions::new()),
            in_flight: Arc::new(DashMap::new()),
            mcp_session_gauge: Arc::new(AtomicU32::new(0)),
            server_mode,
            read_only: false,
            auth_token: Some(auth_token),
            admin_token,
            permission_source,
            client_rate_limiter: Arc::new(HttpRateLimiter::new(RATE_LIMIT_PER_MIN)),
            auth_failure_limiter: Arc::new(
                nestweaver_schema::http_auth::AuthRateLimiter::for_auth_failures(),
            ),
            tool_timeout: Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SECS),
            #[cfg(test)]
            test_dispatch_delay: None,
            #[cfg(test)]
            test_dispatch_hook: None,
            embed_model: Arc::new(tokio::sync::RwLock::new(None)),
            brain_status_provider: None,
            embed_model_provider: None,
            search_index_provider: None,
            #[cfg(feature = "daemon")]
            federation: None,
        }
    }
}

/// Spawn a background task that removes sessions idle longer than `SESSION_TTL_SECS`.
/// Accepts a shutdown receiver; the loop exits when the shutdown signal fires.
pub fn spawn_session_sweeper(
    sessions: Arc<McpSessions>,
    gauge: Arc<AtomicU32>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let interval = std::time::Duration::from_secs(SWEEP_INTERVAL_SECS);
        loop {
            tokio::select! {
                _ = tokio::time::sleep(interval) => {
                    sessions.sweep_idle(Instant::now(), &gauge);
                }
                _ = shutdown_rx.changed() => break,
            }
        }
    });
}

/// Spawn a background task that evicts rate-limit buckets idle longer than
/// [`BUCKET_TTL_SECS`], mirroring [`spawn_session_sweeper`]. Without this the
/// limiter's `buckets` map grows without bound — it gains an entry for every
/// distinct client key ever seen and never releases one.
/// Accepts a shutdown receiver; the loop exits when the shutdown signal fires.
pub fn spawn_bucket_sweeper(
    limiter: Arc<HttpRateLimiter>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let interval = Duration::from_secs(SWEEP_INTERVAL_SECS);
        let ttl = Duration::from_secs(BUCKET_TTL_SECS);
        loop {
            tokio::select! {
                _ = tokio::time::sleep(interval) => {
                    let now = (limiter.clock)();
                    limiter.sweep_idle_buckets(now, ttl);
                }
                _ = shutdown_rx.changed() => break,
            }
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppliedLimit {
    param: &'static str,
    requested: u64,
    applied: u64,
}

/// Validate depth parameters and cap result-count parameters in tool arguments.
///
/// Depth above [`MAX_DEPTH`] is rejected because traversals become ambiguous
/// and expensive. Result counts above [`MAX_RESULTS`] are capped and disclosed
/// on the MCP response metadata so callers know the returned page was bounded.
fn apply_safeguard_params(arguments: &mut Value) -> Result<Vec<AppliedLimit>, String> {
    let mut limits = Vec::new();
    if let Some(obj) = arguments.as_object_mut() {
        for key in &["depth", "max_depth"] {
            if let Some(val) = obj.get_mut(*key)
                && let Some(n) = val.as_u64()
                && n > MAX_DEPTH
            {
                return Err(format!(
                    "invalid-argument: parameter '{key}' requested depth {n}, maximum allowed depth is {MAX_DEPTH}"
                ));
            }
        }
        for key in &["limit", "max_results"] {
            if let Some(val) = obj.get_mut(*key)
                && let Some(n) = val.as_u64()
                && n > MAX_RESULTS
            {
                tracing::warn!(
                    param = key,
                    requested = n,
                    capped = MAX_RESULTS,
                    "clamped parameter"
                );
                limits.push(AppliedLimit {
                    param: key,
                    requested: n,
                    applied: MAX_RESULTS,
                });
                *val = Value::Number(serde_json::Number::from(MAX_RESULTS));
            }
        }
    }
    Ok(limits)
}

fn add_limit_metadata(mut result: Value, limits: &[AppliedLimit]) -> Value {
    if limits.is_empty() {
        return result;
    }

    if let Some(obj) = result.as_object_mut() {
        let meta = obj.entry("_meta").or_insert_with(|| json!({}));
        if let Some(meta_obj) = meta.as_object_mut() {
            meta_obj.insert(
                "limits".to_string(),
                Value::Array(
                    limits
                        .iter()
                        .map(|limit| {
                            json!({
                                "param": limit.param,
                                "requested": limit.requested,
                                "applied": limit.applied,
                                "reason": "server_cap",
                            })
                        })
                        .collect(),
                ),
            );
        }
    }

    crate::output_budget::finalize(result)
}

/// Inject provenance into the MCP result envelope so a raw client hitting this
/// daemon's `/mcp` endpoint gets in-band source metadata — the fan-out boundary should emit the
/// contract (federated-search norm: Elasticsearch `_clusters`, Trino coordinator; MCP `_meta` is
/// server-produced). Keys are domain-namespaced per the MCP `_meta` prefix rule.
///
/// When `upstream_source` is `Some(name)` the daemon federated a two-tier tool
/// against that upstream: scope is `"federated"` and the sources list carries
/// both the daemon and the contributing upstream. When `None` — no upstream
/// configured, an upstream that could not answer, or a non-two-tier tool — the
/// honest single-node stamp is used: a standalone daemon is ONE node and says
/// so, so a raw client learns in-band that the response was not federated.
///
/// `stale_repos` is stamped on EVERY result (empty when no upstream is
/// configured) so staleness reporting is uniform across all tools, not just the
/// federated ones — a caller can always read which repos the local index is
/// behind an upstream on.
fn add_provenance_metadata(
    payload: &mut Value,
    upstream_source: Option<&str>,
    stale_repos: &[String],
) {
    // nw-315. This used to write `nestweaver.io/sources` / `nestweaver.io/scope`
    // / `nestweaver.io/stale_repos` onto the OUTER `tools/call` envelope — a
    // THIRD spelling of the same three facts, in a different place, so an HTTP
    // MCP client and a CLI user learned the provenance of the same answer under
    // different key names and a stdio client learned it not at all. There is
    // now one author (`nestweaver_schema::provenance`), one spelling, and one
    // location: the payload, which is where both CLI routes have always put it
    // and what `SERVER_INSTRUCTIONS` promises.
    //
    // `set`, not `ensure`: `tools::dispatch` has already stamped the honest but
    // narrow local verdict, and this boundary knows strictly more — it can name
    // the contributing upstream and carry the federation health check's
    // staleness verdict, neither of which the tool layer can compute.
    match upstream_source {
        Some(name) => {
            nestweaver_schema::provenance::set(payload, "federated", &["daemon", name], stale_repos)
        }
        None => {
            nestweaver_schema::provenance::set(payload, "single-node", &["daemon"], stale_repos)
        }
    }
}

/// Client-facing text for a tool that exceeded [`DEFAULT_TOOL_TIMEOUT_SECS`].
///
/// nw-883: a mutating tool cannot be aborted, so the honest report is "still
/// running, outcome unknown", never a plain failure a client would retry.
fn tool_timeout_message(name: &str, mutation: bool) -> String {
    if mutation {
        format!(
            "{name} is still running after {DEFAULT_TOOL_TIMEOUT_SECS}s and was NOT cancelled: \
             it may still complete and commit. Do not retry; check the result (for example \
             with brain_status) before re-issuing it."
        )
    } else {
        format!("{name} query exceeded {DEFAULT_TOOL_TIMEOUT_SECS}s timeout")
    }
}

/// Check per-session rate limit. Returns `true` if the request is allowed.
fn check_session_rate_limit(sessions: &McpSessions, session_id: &str) -> bool {
    let mut entries = sessions.entries.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = entries.get_mut(session_id) {
        let now = Instant::now();
        let elapsed = now.duration_since(entry.rate_window_start);
        if elapsed >= Duration::from_secs(60) {
            entry.request_count = 1;
            entry.rate_window_start = now;
            entry.last_active = now;
            return true;
        }
        if entry.request_count >= RATE_LIMIT_PER_MIN {
            return false;
        }
        entry.request_count += 1;
        entry.last_active = now;
        true
    } else {
        // A concurrent explicit close must not become a stateless dispatch.
        false
    }
}

/// Derive the rate-limit bucket key for a request.
///
/// nw-907: the key is the PRINCIPAL, never the client-supplied
/// `mcp-session-id`. A session id is mintable on demand (each `initialize`
/// creates one), so keying on it let a single token multiply its request
/// budget by minting sessions. For an authenticated request the principal is
/// the bearer token and its role (`tok:<role>:<first 16 hex of sha256>`); the
/// raw token is never part of the key, and the peer address is NOT used, so a
/// token cannot multiply its budget by changing source address. Without auth
/// the only identity is the peer IP, else a single shared anonymous bucket.
/// Per-session fairness is still enforced separately by
/// [`check_session_rate_limit`], which draws in addition to this bucket.
fn http_client_rate_limit_key(
    provided_bearer: Option<&str>,
    peer_ip: Option<std::net::IpAddr>,
    admin_bypass_rate_limit: bool,
) -> String {
    use sha2::{Digest, Sha256};
    if let Some(token) = provided_bearer {
        let role = if admin_bypass_rate_limit {
            "admin"
        } else {
            "query"
        };
        let digest = Sha256::digest(token.as_bytes());
        let mut hex = String::with_capacity(16);
        for byte in &digest[..8] {
            hex.push_str(&format!("{byte:02x}"));
        }
        return format!("tok:{role}:{hex}");
    }
    if let Some(ip) = peer_ip {
        return format!("ip:{ip}");
    }
    "anonymous-stateless".to_string()
}

/// Build an axum [`Router`] for MCP requests and owner-validated termination.
pub fn router(state: Arc<McpHttpState>) -> Router {
    Router::new()
        .route("/mcp", post(handle_mcp).delete(close_mcp_session))
        .with_state(state)
}

/// Optional peer-address extractor.
///
/// `ConnectInfo<SocketAddr>` *rejects* the request when connection info is
/// absent (`oneshot` in tests supplies none; the daemon injects it on both the
/// plaintext and daemon-terminated TLS listeners), and axum 0.8 does not implement
/// `OptionalFromRequestParts` for it. This wrapper reads the `ConnectInfo`
/// extension directly and yields `None` instead of failing, so the handler can
/// fall back to a different rate-limit identity.
struct OptionalPeerAddr(Option<SocketAddr>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for OptionalPeerAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| *addr),
        ))
    }
}

/// Build a JSON-RPC 2.0 error response tuple in the exact shape `handle_mcp`
/// returns, so its several early-rejection paths (session / rate-limit / parse /
/// auth / method-not-found) can't drift in envelope structure.
fn jsonrpc_error(status: axum::http::StatusCode, id: Value, code: i32, message: &str) -> Response {
    (
        status,
        HeaderMap::new(),
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        })),
    )
        .into_response()
}

fn jsonrpc_http_response(
    notification: bool,
    status: axum::http::StatusCode,
    headers: HeaderMap,
    body: Value,
) -> Response {
    if notification {
        // JSON-RPC notifications are dispatched but never produce a JSON-RPC
        // response. HTTP still needs a transport response, so use an empty 202.
        (axum::http::StatusCode::ACCEPTED, headers).into_response()
    } else {
        (status, headers, Json(body)).into_response()
    }
}

/// Add a `Retry-After` header (whole seconds) to a response.
fn with_retry_after(mut response: Response, seconds: u64) -> Response {
    if let Ok(value) = axum::http::HeaderValue::from_str(&seconds.max(1).to_string()) {
        response.headers_mut().insert("retry-after", value);
    }
    response
}

/// Seconds until the per-session request window resets (at least 1).
fn session_window_retry_after(sessions: &McpSessions, session_id: &str) -> u64 {
    let entries = sessions.entries.lock().unwrap_or_else(|e| e.into_inner());
    entries
        .get(session_id)
        .map(|entry| {
            RATE_LIMIT_WINDOW_SECS
                .saturating_sub(entry.rate_window_start.elapsed().as_secs())
                .max(1)
        })
        .unwrap_or(RATE_LIMIT_WINDOW_SECS)
}

fn jsonrpc_http_error(
    notification: bool,
    status: axum::http::StatusCode,
    id: Value,
    code: i32,
    message: &str,
) -> Response {
    if notification {
        (status, HeaderMap::new()).into_response()
    } else {
        jsonrpc_error(status, id, code, message)
    }
}

/// Return the authenticated admin role using exactly the same query/admin
/// bearer rules for POST and DELETE. Absent query auth keeps anonymous mode.
fn authenticate_bearer(state: &McpHttpState, provided: Option<&str>) -> Option<bool> {
    use subtle::ConstantTimeEq;
    let Some(query) = &state.auth_token else {
        return Some(false);
    };
    let bearer = provided?;
    let query_matches = bool::from(bearer.as_bytes().ct_eq(query.as_bytes()));
    let admin_matches = state
        .admin_token
        .as_ref()
        .is_some_and(|admin| bool::from(bearer.as_bytes().ct_eq(admin.as_bytes())));
    (query_matches || admin_matches).then_some(admin_matches)
}

/// nw-1107: count one failed authentication against the peer (server mode
/// only). Returns the `Retry-After` seconds when the peer has exhausted its
/// failure budget. The bucket is keyed by the peer alone: the presented token
/// is attacker-chosen. Shared by `POST /mcp` and `DELETE /mcp`.
///
/// nw-oy9s: the key folds IPv6 to its /64 and canonicalises IPv4-mapped
/// addresses, and the limiter caps its keys, refusing a new key with 429 when
/// full. A request with no peer shares the `anonymous-stateless` bucket.
fn auth_failure_throttle(state: &McpHttpState, peer_ip: Option<std::net::IpAddr>) -> Option<u64> {
    if !state.server_mode {
        return None;
    }
    state.auth_failure_limiter.record_failure(peer_ip)
}

/// Explicit session termination (MCP Streamable HTTP session management).
/// Closing registry membership does not cancel or abort an admitted mutation.
async fn close_mcp_session(
    State(state): State<Arc<McpHttpState>>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(nestweaver_schema::http_auth::bearer_token);
    let Some(admin) = authenticate_bearer(&state, bearer) else {
        if let Some(retry_after) = auth_failure_throttle(&state, peer_addr.map(|a| a.ip())) {
            return with_retry_after(
                axum::http::StatusCode::TOO_MANY_REQUESTS.into_response(),
                retry_after,
            );
        }
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(id) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) else {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    };
    let principal = SessionPrincipal::authenticated(bearer, admin, state.auth_token.is_some());
    if state
        .sessions
        .close(id, &principal, &state.mcp_session_gauge)
    {
        axum::http::StatusCode::NO_CONTENT.into_response()
    } else {
        axum::http::StatusCode::NOT_FOUND.into_response()
    }
}

async fn handle_mcp(
    State(state): State<Arc<McpHttpState>>,
    // Peer address, populated by `into_make_service_with_connect_info` on the
    // plaintext listener and injected per connection on the daemon-terminated
    // TLS listener; `None` only in unit tests (`oneshot`) and embedders that
    // supply none. When absent we fall back to the bearer identity for keying.
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    raw_request: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let peer_ip = peer_addr.map(|addr| addr.ip());
    let provided_bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(nestweaver_schema::http_auth::bearer_token);
    let admin_bypass_rate_limit = match authenticate_bearer(&state, provided_bearer) {
        Some(admin) => admin,
        None => {
            let notification = raw_request
                .as_ref()
                .ok()
                .and_then(|Json(value)| crate::protocol::validate_request(value.clone()).ok())
                .is_some_and(|request| request.id.is_none());
            if let Some(retry_after) = auth_failure_throttle(&state, peer_ip) {
                return with_retry_after(
                    jsonrpc_http_error(
                        notification,
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        Value::Null,
                        error_code::INVALID_REQUEST,
                        "rate limit exceeded: too many failed authentication attempts per minute",
                    ),
                    retry_after,
                );
            }
            return jsonrpc_http_error(
                notification,
                axum::http::StatusCode::UNAUTHORIZED,
                Value::Null,
                error_code::INVALID_REQUEST,
                "unauthorized: valid Bearer token required",
            );
        }
    };
    let principal = SessionPrincipal::authenticated(
        provided_bearer,
        admin_bypass_rate_limit,
        state.auth_token.is_some(),
    );

    let apply_untrusted_rate_limit = || {
        if !state.server_mode || admin_bypass_rate_limit {
            return None;
        }
        let client_key = http_client_rate_limit_key(provided_bearer, peer_ip, false);
        state
            .client_rate_limiter
            .try_acquire(&client_key)
            .err()
            .map(|retry_after| {
                with_retry_after(
                    jsonrpc_error(
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        Value::Null,
                        error_code::INVALID_REQUEST,
                        "rate limit exceeded: too many requests per minute",
                    ),
                    retry_after,
                )
            })
    };

    let raw_request = match raw_request {
        Ok(Json(value)) => value,
        Err(error) => {
            if let Some(response) = apply_untrusted_rate_limit() {
                return response;
            }
            return jsonrpc_error(
                axum::http::StatusCode::OK,
                Value::Null,
                error_code::PARSE_ERROR,
                &format!("invalid JSON: {error}"),
            );
        }
    };

    let req = match crate::protocol::validate_request(raw_request) {
        Ok(request) => request,
        Err(error) => {
            // Invalid envelopes cannot supply a trusted session id. They still
            // consume the server-mode client bucket so malformed traffic
            // cannot bypass the normal boundary limiter.
            if let Some(response) = apply_untrusted_rate_limit() {
                return response;
            }
            return jsonrpc_error(
                axum::http::StatusCode::OK,
                error.response_id,
                error_code::INVALID_REQUEST,
                &error.message,
            );
        }
    };
    let notification = req.id.is_none();
    if let Err(message) = crate::protocol::validate_method_params(&req) {
        return jsonrpc_http_error(
            notification,
            axum::http::StatusCode::OK,
            req.id.clone().unwrap_or(Value::Null),
            error_code::INVALID_PARAMS,
            &message,
        );
    }

    let id = req.id.clone().unwrap_or(Value::Null);

    // Track the session: look up an existing one or note that we need a new one.
    let session_id = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // Ownership is checked before bookkeeping, rate limits, cancellation or
    // dispatch. Unknown, expired and other-principal IDs share the same 404,
    // including notifications, so the endpoint is not a session-existence oracle.
    let _session_request = if req.method != "initialize" {
        if let Some(ref sid) = session_id {
            match state
                .sessions
                .admit(sid, &principal, &state.mcp_session_gauge)
            {
                Some(request) => Some(request),
                None => {
                    return jsonrpc_http_error(
                        notification,
                        axum::http::StatusCode::NOT_FOUND,
                        id.clone(),
                        error_code::INVALID_REQUEST,
                        "unknown or expired session ID — please re-initialize",
                    );
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    // Per-session rate limiting (server mode only).
    if state.server_mode {
        let client_key =
            http_client_rate_limit_key(provided_bearer, peer_ip, admin_bypass_rate_limit);

        if !admin_bypass_rate_limit
            && let Err(retry_after) = state.client_rate_limiter.try_acquire(&client_key)
        {
            return with_retry_after(
                jsonrpc_http_error(
                    notification,
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Value::Null,
                    error_code::INVALID_REQUEST,
                    "rate limit exceeded: too many requests per minute",
                ),
                retry_after,
            );
        }

        // Admin tokens are never throttled by the per-session limiter either,
        // matching the client-IP limiter above and the gRPC interceptor
        // (auth.rs checks `if !is_admin` before rate limiting). The check
        // still runs so `last_active`/`request_count` bookkeeping stays fresh
        // for the session sweeper — only the rejection is skipped. Without
        // the bypass an admin client got 429 at request RATE_LIMIT_PER_MIN+1.
        if req.method != "initialize"
            && let Some(ref sid) = session_id
            && !check_session_rate_limit(&state.sessions, sid)
            && !admin_bypass_rate_limit
        {
            return with_retry_after(
                jsonrpc_http_error(
                    notification,
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Value::Null,
                    error_code::INVALID_REQUEST,
                    "rate limit exceeded: too many requests per session per minute",
                ),
                session_window_retry_after(&state.sessions, sid),
            );
        }
    } else if req.method != "initialize"
        && let Some(ref sid) = session_id
    {
        let mut entries = state
            .sessions
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(sid) {
            entry.request_count += 1;
        }
    }

    // Fingerprints separate equal request IDs even after a token rotation.
    let cancellation_prefix = session_id
        .as_ref()
        .map(|sid| principal.cancellation_prefix(sid));
    if req.method == "notifications/cancelled" {
        if let (Some(prefix), Some(request_id)) = (
            &cancellation_prefix,
            req.params
                .as_ref()
                .and_then(|params| params.get("requestId")),
        ) && let Some(flag) = state.in_flight.get(&format!("{prefix}{request_id}"))
        {
            flag.store(true, Ordering::Release);
        }
        return axum::http::StatusCode::ACCEPTED.into_response();
    }

    let response = match req.method.as_str() {
        "initialize" => {
            let Some(new_id) = state
                .sessions
                .initialize(principal, &state.mcp_session_gauge)
            else {
                let mut response = jsonrpc_http_error(
                    notification,
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    id.clone(),
                    error_code::INVALID_REQUEST,
                    "session capacity reached — close an unused session or retry after expiry",
                );
                response
                    .headers_mut()
                    .insert("retry-after", "60".parse().unwrap());
                return response;
            };

            let mut resp_headers = HeaderMap::new();
            resp_headers.insert("mcp-session-id", new_id.parse().unwrap());

            let body = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION,
                    },
                    "instructions": crate::SERVER_INSTRUCTIONS,
                }
            });

            return jsonrpc_http_response(
                notification,
                axum::http::StatusCode::OK,
                resp_headers,
                body,
            );
        }

        "notifications/initialized" | "initialized" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": null,
        }),

        "tools/list" => {
            let cursor = req
                .params
                .as_ref()
                .and_then(|params| params.get("cursor"))
                .and_then(Value::as_str);
            match tools::tool_list_page(state.lite, state.read_only, cursor) {
                Ok(page) => json!({"jsonrpc":"2.0","id":id,"result":page}),
                Err(message) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":error_code::INVALID_PARAMS,"message":message}})
                }
            }
        }

        "tools/call" => {
            let mut params = req.params.unwrap_or(Value::Null);
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .map(String::from);
            let arguments = params
                .get_mut("arguments")
                .map(Value::take)
                .unwrap_or(Value::Object(serde_json::Map::new()));

            let Some(name) = name else {
                return jsonrpc_http_error(
                    notification,
                    axum::http::StatusCode::OK,
                    id.clone(),
                    error_code::INVALID_PARAMS,
                    "tools/call: 'name' is required",
                );
            };

            // nw-558: one spelling per argument from here on.
            let arguments = tools::canonicalize_tool_arguments(&name, arguments);
            if let Err(error) = tools::validate_tool_arguments(&name, &arguments) {
                return jsonrpc_http_response(
                    notification,
                    axum::http::StatusCode::OK,
                    HeaderMap::new(),
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": tools::wrap_tool_error(&error.to_string()),
                    }),
                );
            }

            // Read-only snapshot replica: reject EVERY mutating tool before
            // dispatch, regardless of auth/admin. A replica opens its store
            // read-only, so a mutating tool would otherwise dispatch and fail
            // mid-stream at the storage layer (finding #10) on the very surface
            // a replica exists to serve. An admin token must NOT bypass this —
            // there is no writable store to mutate. Mirrors the gRPC
            // `ReadOnlyGuard` chokepoint.
            if state.read_only && MUTATING_TOOLS.contains(&name.as_str()) {
                return jsonrpc_http_error(
                    notification,
                    axum::http::StatusCode::OK,
                    id.clone(),
                    error_code::INVALID_REQUEST,
                    &format!(
                        "this daemon serves a read-only snapshot replica; \
                         tool '{}' is not available",
                        name
                    ),
                );
            }

            // C3: Mutating tools require admin token when auth is configured.
            if MUTATING_TOOLS.contains(&name.as_str())
                && state.auth_token.is_some()
                && !admin_bypass_rate_limit
            {
                return jsonrpc_http_error(
                    notification,
                    axum::http::StatusCode::FORBIDDEN,
                    id.clone(),
                    error_code::INVALID_REQUEST,
                    &format!("tool '{}' is mutating and requires the admin token", name),
                );
            }

            let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mutation = MUTATING_TOOLS.contains(&name.as_str());
            let _in_flight = if let Some(prefix) = &cancellation_prefix {
                let key = format!("{prefix}{id}");
                match state.in_flight.entry(key.clone()) {
                    dashmap::mapref::entry::Entry::Occupied(_) => {
                        return jsonrpc_error(
                            axum::http::StatusCode::OK,
                            id.clone(),
                            error_code::INVALID_REQUEST,
                            "request id is already in flight in this session",
                        );
                    }
                    dashmap::mapref::entry::Entry::Vacant(entry) => {
                        entry.insert(cancel_flag.clone());
                    }
                }
                Some(HttpInFlight {
                    entries: state.in_flight.clone(),
                    key,
                    flag: cancel_flag.clone(),
                    cancel_on_drop: !mutation,
                })
            } else {
                None
            };

            let store = state.store.clone();
            let tantivy = match &state.search_index_provider {
                Some(provider) => provider.search_index(),
                None => state.tantivy.clone(),
            };
            let db_path = state.db_path.clone();
            let instance_cfg = nestweaver_engine::config::retrieval_config_for_dispatch(
                &state.instance_cfg,
                &state.runtime_retrieval_weights,
            );
            let lite = state.lite;
            let server_mode = state.server_mode;
            #[cfg(feature = "daemon")]
            let federation = state.federation.clone();

            // Resolve the caller's per-repo visibility (R9/R9b). A disabled policy
            // (no `[authz]`, the single-trust-domain default) short-circuits to
            // `All` with NO per-request repo listing — the hot path pays nothing.
            // Only an enabled policy maps the (already-validated) bearer to an
            // identity — admin token → Admin, query token → Token(<value>),
            // anything else → Anonymous — and lists repos to resolve visibility.
            // nw-043: a store ERROR while listing fails the request loudly
            // (JSON-RPC error, non-200, after one retry) instead of silently
            // redacting everything — a silent full redaction reads as a valid
            // empty result. Mirrors the daemon boundary; `Some(&All)` makes
            // blast_radius redaction a no-op.
            let status_provider = if name == "brain_status" {
                state.brain_status_provider.clone()
            } else {
                None
            };
            let identity = resolve_identity(
                provided_bearer,
                state.admin_token.as_deref(),
                state.auth_token.as_deref(),
            );
            let visible = if status_provider.is_some() {
                // Status fails closed for restricted policy; administrator
                // resolution needs no graph catalogue. The daemon repeats its
                // current authorization before touching a cached observation.
                if state.permission_source.is_enabled() {
                    state.permission_source.visible_repos(&identity, &[])
                } else {
                    nestweaver_engine::authz::VisibleRepos::All
                }
            } else if state.permission_source.is_enabled() {
                use nestweaver_engine::authz::{AuthzRepoListing, classify_repo_listing};
                let identity = resolve_identity(
                    provided_bearer,
                    state.admin_token.as_deref(),
                    state.auth_token.as_deref(),
                );
                match classify_repo_listing(store.list_repos(None), || store.list_repos(None)) {
                    AuthzRepoListing::Resolve(repos) => {
                        state.permission_source.visible_repos(&identity, &repos)
                    }
                    AuthzRepoListing::FailLoud(msg) => {
                        return jsonrpc_http_error(
                            notification,
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            id.clone(),
                            error_code::INTERNAL_ERROR,
                            &msg,
                        );
                    }
                }
            } else {
                nestweaver_engine::authz::VisibleRepos::All
            };

            // Read the embed model Arc outside the blocking thread (matches the
            // gRPC handler pattern in server.rs), then drop the RwLock guard.
            let embed_arc = if let Some(provider) = &state.embed_model_provider {
                provider.current_model()
            } else {
                let guard = state.embed_model.read().await;
                guard.clone()
            };

            // Validate depth and cap result-count parameters to server caps so
            // MCP clients cannot request unbounded traversals or result sets.
            let mut arguments = arguments;
            let mut applied_limits = Vec::new();
            if server_mode {
                match apply_safeguard_params(&mut arguments) {
                    Ok(limits) => applied_limits = limits,
                    Err(message) => {
                        return jsonrpc_http_error(
                            notification,
                            axum::http::StatusCode::OK,
                            id.clone(),
                            error_code::INVALID_PARAMS,
                            &message,
                        );
                    }
                }
            }

            // The federation coordinator (below, after local dispatch) queries
            // the upstream with the SAME (post-safeguard) arguments the local
            // tier saw. Capture them now, before `arguments` is moved into the
            // blocking dispatch closure — but only when an upstream is actually
            // configured, so the common single-node daemon pays no clone. Keep
            // the caller's resolved visibility with those arguments: the local
            // dispatch consumes its copy on the blocking thread, while the
            // post-local federation gate must make its decision from the same
            // authorization verdict before any upstream I/O.
            #[cfg(feature = "daemon")]
            let fed_capture = federation
                .as_ref()
                .map(|_| (arguments.clone(), visible.clone()));

            // Run tool dispatch on a blocking thread — graph queries are
            // CPU-bound and must not starve the tokio runtime.
            // Wrap in a timeout to match the gRPC safeguard behaviour. The
            // cancel flag is shared with the blocking dispatch so a timeout
            // doesn't just abandon the await — cancellable walks (impact,
            // dead_code, flow_trace, vector search) observe the flag and stop.
            let timeout = state.tool_timeout;
            #[cfg(test)]
            let test_dispatch_delay = state.test_dispatch_delay;
            #[cfg(test)]
            let test_dispatch_hook = state.test_dispatch_hook.clone();
            let tool_name = name.clone();
            let dispatch_cancel = std::sync::Arc::clone(&cancel_flag);
            // The worker, not its HTTP waiter, is the lifetime authority.
            // Dropping a JoinHandle on timeout/disconnect cannot abort an
            // already-running blocking query or mutation.
            let dispatch_session = _session_request.clone();
            let work = tokio::time::timeout(timeout, async move {
                if let Some(provider) = status_provider {
                    let _active_session = dispatch_session;
                    return Ok(async {
                        tools::enforce_lite_tool_allowed(&tool_name, lite)?;
                        let arguments =
                            tools::admit_tool_arguments(&tool_name, arguments, Some(&visible))?;
                        provider(
                            arguments,
                            identity,
                            nestweaver_schema::ToolDeliveryProfile::BoundedMcp,
                        )
                        .await
                    }
                    .await);
                }
                tokio::task::spawn_blocking(move || {
                    let _active_session = dispatch_session;
                    #[cfg(test)]
                    if let Some(hook) = test_dispatch_hook {
                        hook();
                    }
                    #[cfg(test)]
                    if let Some(delay) = test_dispatch_delay {
                        std::thread::sleep(delay);
                    }
                    let _delivery = tools::scoped_tool_delivery(
                        nestweaver_schema::ToolDeliveryProfile::BoundedMcp,
                    );
                    tools::set_current_db_path(db_path);
                    tools::set_lite_mode(lite);
                    tools::set_current_instance_config(instance_cfg);
                    // Match the gRPC handler: server-only code paths (read_symbols
                    // via git, brain_status) key off this thread-local. Without it,
                    // HTTP requests in server mode read from an empty filesystem and
                    // return empty bodies.
                    tools::set_server_mode(server_mode);

                    tools::dispatch_cancellable(
                        &store,
                        tantivy.as_deref(),
                        &tool_name,
                        arguments,
                        embed_arc.as_deref(),
                        Some(&dispatch_cancel),
                        Some(&visible),
                    )
                })
                .await
            });
            let result = tokio::select! {
                result = work => result,
                _ = async {
                    if mutation { std::future::pending::<()>().await; }
                    while !cancel_flag.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => return axum::http::StatusCode::ACCEPTED.into_response(),
            };
            // A mutation remains awaited while its retained worker owns the
            // write. Cancellation suppresses the response, not the commit.
            if cancel_flag.load(Ordering::Acquire) {
                return axum::http::StatusCode::ACCEPTED.into_response();
            }

            match result {
                Ok(Ok(Ok(value))) => {
                    // Federation coordinator step: run AFTER the local dispatch
                    // and BEFORE envelope assembly. For a `TwoTier`-routed tool
                    // with a healthy upstream configured, this fans the local
                    // result out into a `{ local_impact, org_wide_impact }`
                    // envelope; otherwise the local value passes through
                    // untouched. `stale_repos` is the cached staleness verdict,
                    // stamped on every result (empty without an upstream).
                    #[cfg(feature = "daemon")]
                    let (value, upstream_source, stale_repos) = match (&federation, fed_capture) {
                        (Some(fed), Some((fed_args, fed_visible))) => {
                            let expose_staleness =
                                matches!(fed_visible, nestweaver_engine::authz::VisibleRepos::All);
                            let federated = crate::session::await_cancellable(
                                (!mutation).then_some(&cancel_flag),
                                async {
                                    Ok(crate::federation::federate_two_tier(
                                        fed,
                                        &name,
                                        &fed_args,
                                        value,
                                        &fed_visible,
                                    )
                                    .await)
                                },
                            )
                            .await;
                            let (v, src) = match federated {
                                Ok(value) => value,
                                Err(_) => return axum::http::StatusCode::ACCEPTED.into_response(),
                            };
                            if cancel_flag.load(Ordering::Acquire) {
                                return axum::http::StatusCode::ACCEPTED.into_response();
                            }
                            let stale_repos = if expose_staleness {
                                fed.stale_repos()
                            } else {
                                // The cached verdict contains org-wide repo
                                // URLs and is not keyed by caller scope.
                                Vec::new()
                            };
                            (v, src, stale_repos)
                        }
                        _ => (value, None, Vec::new()),
                    };
                    #[cfg(not(feature = "daemon"))]
                    let (value, upstream_source, stale_repos): (
                        Value,
                        Option<String>,
                        Vec<String>,
                    ) = (value, None, Vec::new());

                    // Provenance goes on the PAYLOAD, before wrapping, so the
                    // key an HTTP client reads is the key a stdio client and a
                    // CLI user read (nw-315).
                    let mut value = value;
                    add_provenance_metadata(&mut value, upstream_source.as_deref(), &stale_repos);
                    let result =
                        add_limit_metadata(tools::wrap_tool_result(value), &applied_limits);
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    })
                }
                Ok(Ok(Err(e))) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tools::wrap_tool_failure(&name, &e),
                }),
                Ok(Err(e)) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tools::wrap_tool_error(&format!("dispatch panicked: {e}")),
                }),
                Err(_elapsed) => {
                    // nw-883: a mutating tool is NOT cancellable (the flag is not
                    // honoured mid-write and the retained worker keeps the write
                    // gate), so it will still commit after this response. Do not
                    // trip the flag for it, and do not claim it failed.
                    if !mutation {
                        // Trip the shared flag so the still-running blocking walk
                        // stops cooperatively instead of burning a blocking thread
                        // to completion after the response has already been sent.
                        // `Relaxed` on both sides: this is a lone standalone
                        // cancellation bool that publishes no other state, so it
                        // needs no release/acquire pairing — matching the BFS
                        // readers (store/traverse.rs, engine/dead_code.rs,
                        // mcp/tools.rs) that load it `Relaxed`.
                        cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    tracing::warn!(tool = %name, mutation, timeout_secs = DEFAULT_TOOL_TIMEOUT_SECS, "MCP tool dispatch timed out");
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": tools::wrap_tool_error(&tool_timeout_message(&name, mutation)),
                    })
                }
            }
        }

        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {},
        }),

        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": error_code::METHOD_NOT_FOUND,
                "message": crate::tools::method_not_implemented_message(other),
            }
        }),
    };

    jsonrpc_http_response(
        notification,
        axum::http::StatusCode::OK,
        HeaderMap::new(),
        response,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// nw-315. The HTTP boundary used to stamp `nestweaver.io/*` keys on the
    /// outer envelope while the CLI stamped bare `scope`/`sources`/`stale_repos`
    /// on the payload and stdio stamped nothing — three spellings of one fact,
    /// which is why nobody noticed the third route had none. One author now, so
    /// this test asserts the SPELLING as well as the values.
    #[test]
    fn provenance_metadata_uses_the_one_spelling_on_the_payload() {
        let mut out = json!({ "repos": [] });
        add_provenance_metadata(&mut out, None, &[]);
        let meta = &out["_meta"];
        assert_eq!(meta["scope"], json!("single-node"));
        assert_eq!(meta["sources"], json!(["daemon"]));
        // Staleness is stamped uniformly — empty when no upstream is configured.
        assert_eq!(meta["stale_repos"], json!([]));
        assert!(
            meta.get("nestweaver.io/sources").is_none(),
            "the namespaced spelling is gone, not duplicated: {out}"
        );

        // A federated result names the contributing upstream and flips scope,
        // overriding the tool layer's narrower local stamp.
        let mut fed = json!({ "repos": [], "_meta": { "scope": "local", "sources": ["local"], "stale_repos": [] } });
        add_provenance_metadata(
            &mut fed,
            Some("acme"),
            &["https://github.com/acme/api.git".to_string()],
        );
        assert_eq!(fed["_meta"]["scope"], json!("federated"));
        assert_eq!(fed["_meta"]["sources"], json!(["daemon", "acme"]));
        assert_eq!(
            fed["_meta"]["stale_repos"],
            json!(["https://github.com/acme/api.git"])
        );
    }

    /// Regression guard for the single shared mutating-tool list. Pins the
    /// known set (adding/removing a mutating tool is a deliberate edit) and
    /// asserts entries are unique — a duplicate would mask a typo. Both the
    /// HTTP gate here and the daemon's gRPC gate read this exact const.
    #[test]
    fn mutating_tools_list_is_the_known_set() {
        assert_eq!(
            MUTATING_TOOLS,
            &[
                "brain_add_source",
                "brain_remove_source",
                "brain_memory_consolidate",
                "set_extension",
                "unset_extension",
                "prune_stale",
                "compact_embeddings",
            ]
        );
        let unique: std::collections::HashSet<_> = MUTATING_TOOLS.iter().collect();
        assert_eq!(
            unique.len(),
            MUTATING_TOOLS.len(),
            "MUTATING_TOOLS must not contain duplicates"
        );
    }

    fn test_app() -> Router {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let state = Arc::new(McpHttpState::new(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            false,
        ));
        router(state)
    }

    fn test_server_app() -> Router {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let state = Arc::new(McpHttpState::new(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
        ));
        router(state)
    }

    fn valid_mutating_arguments(tool: &str) -> Value {
        match tool {
            "brain_add_source" => json!({ "path": "/tmp/not-dispatched" }),
            "brain_remove_source" => json!({ "target": "repo:not-dispatched" }),
            "brain_memory_consolidate" => json!({}),
            "set_extension" => json!({
                "uid": "sym:not-dispatched",
                "key": "reviewed",
                "value": true,
            }),
            "unset_extension" => json!({
                "uid": "sym:not-dispatched",
                "key": "reviewed",
            }),
            "prune_stale" => json!({}),
            "compact_embeddings" => json!({ "dry_run": true }),
            other => panic!("missing schema-valid mutating fixture for {other}"),
        }
    }

    fn test_auth_app() -> Router {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let state = Arc::new(McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            false,
            "query-token".to_string(),
            Some("admin-token".to_string()),
        ));
        router(state)
    }

    fn test_server_auth_app_with_limiter(requests_per_min: u64) -> Router {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
            "shared-query-token".to_string(),
            Some("admin-token".to_string()),
        );
        let frozen = Instant::now();
        state.client_rate_limiter = Arc::new(HttpRateLimiter::new_with_clock(
            requests_per_min,
            Arc::new(move || frozen),
        ));
        let state = Arc::new(state);
        for (sid, token, admin) in [
            ("session-a", "shared-query-token", false),
            ("session-b", "shared-query-token", false),
            ("admin-session", "admin-token", true),
        ] {
            state.sessions.insert(
                sid.to_string(),
                McpSession {
                    id: sid.to_string(),
                    principal: SessionPrincipal::authenticated(Some(token), admin, true),
                    active_requests: 0,
                    created_at: frozen,
                    last_active: frozen,
                    request_count: 0,
                    rate_window_start: frozen,
                },
            );
        }
        router(state)
    }

    #[test]
    fn safeguard_rejects_over_depth_instead_of_clamping() {
        let mut args = json!({
            "depth": MAX_DEPTH + 1,
            "limit": 10,
        });

        let err = apply_safeguard_params(&mut args).unwrap_err();

        assert!(err.contains("invalid-argument"));
        assert!(err.contains("maximum allowed depth"));
        assert_eq!(args["depth"], MAX_DEPTH + 1);
    }

    #[test]
    fn safeguard_caps_result_limit_and_records_metadata() {
        let mut args = json!({
            "limit": MAX_RESULTS + 25,
        });

        let limits = apply_safeguard_params(&mut args).unwrap();
        let result = add_limit_metadata(tools::wrap_tool_result(json!({"ok": true})), &limits);

        assert_eq!(args["limit"], MAX_RESULTS);
        assert_eq!(result["_meta"]["limits"][0]["param"], "limit");
        assert_eq!(result["_meta"]["limits"][0]["requested"], MAX_RESULTS + 25);
        assert_eq!(result["_meta"]["limits"][0]["applied"], MAX_RESULTS);
        assert_eq!(result["structuredContent"]["ok"], true);
    }

    #[test]
    fn final_http_limit_metadata_fits_escaped_dual_result_cap() {
        let limits = vec![
            AppliedLimit {
                param: "limit",
                requested: 10_000,
                applied: MAX_RESULTS
            };
            32
        ];
        let result = add_limit_metadata(
            tools::wrap_tool_result(json!({"nodes":[{"uid":"symbol:a",
            "body":"\"\\\n\u{2028}\u{2029}".repeat(10_000)}],
            "coverage":{"traversal_truncated":true},
            "_meta":{"scope":"hybrid","sources":["local","server"]}})),
            &limits,
        );
        let wire = serde_json::to_string(&result)
            .unwrap()
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        assert!(
            wire.len() <= 40_000,
            "final HTTP metadata included: {} bytes",
            wire.len()
        );
        assert_eq!(result["_meta"]["limits"].as_array().unwrap().len(), 32);
        assert_eq!(
            result["structuredContent"]["coverage"]["traversal_truncated"],
            true
        );
        assert_eq!(
            serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(),
            result["structuredContent"]
        );
    }

    #[test]
    fn rate_limit_rejects_at_limit_within_window() {
        let sessions = McpSessions::new();
        let now = Instant::now();
        sessions.insert(
            "sid".to_string(),
            McpSession {
                id: "sid".to_string(),
                principal: SessionPrincipal::authenticated(None, false, false),
                active_requests: 0,
                created_at: now,
                last_active: now,
                request_count: RATE_LIMIT_PER_MIN,
                rate_window_start: now,
            },
        );

        assert!(!check_session_rate_limit(&sessions, "sid"));
    }

    #[test]
    fn rate_limit_resets_by_window_start_not_last_activity() {
        let sessions = McpSessions::new();
        let now = Instant::now();
        sessions.insert(
            "sid".to_string(),
            McpSession {
                id: "sid".to_string(),
                principal: SessionPrincipal::authenticated(None, false, false),
                active_requests: 0,
                created_at: now - Duration::from_secs(120),
                last_active: now,
                request_count: RATE_LIMIT_PER_MIN,
                rate_window_start: now - Duration::from_secs(61),
            },
        );

        assert!(check_session_rate_limit(&sessions, "sid"));
        let session = sessions.get("sid").unwrap();
        assert_eq!(session.request_count, 1);
    }

    #[test]
    fn http_rate_limiter_rejects_after_capacity_with_frozen_clock() {
        // Freeze the clock so the bucket never refills, making the rate-limit
        // boundary exact and independent of wall-clock timing.
        let frozen = Instant::now();
        let limiter = HttpRateLimiter::new_with_clock(RATE_LIMIT_PER_MIN, Arc::new(move || frozen));

        // The first RATE_LIMIT_PER_MIN requests for one client consume the
        // full bucket and succeed.
        for i in 0..RATE_LIMIT_PER_MIN {
            assert!(
                limiter.check("client-a"),
                "request {i} should be allowed within capacity"
            );
        }

        // The next request has no tokens left and is rejected (the 429 path).
        assert!(
            !limiter.check("client-a"),
            "request beyond capacity must be rate limited with a frozen clock"
        );

        // Rate limiting is per-client: a different key starts with a full bucket.
        assert!(
            limiter.check("client-b"),
            "a distinct client must not be limited by another client's usage"
        );
    }

    #[test]
    fn sweep_idle_buckets_evicts_entries_idle_past_ttl() {
        let frozen = Instant::now();
        let limiter = HttpRateLimiter::new_with_clock(RATE_LIMIT_PER_MIN, Arc::new(move || frozen));

        // Touch three distinct clients so each gets a bucket (last_refill = frozen).
        for key in ["a", "b", "c"] {
            assert!(limiter.check(key));
        }
        assert_eq!(limiter.buckets.len(), 3);

        // Sweeping at the frozen instant evicts nothing — every bucket is fresh.
        let ttl = Duration::from_secs(BUCKET_TTL_SECS);
        assert_eq!(limiter.sweep_idle_buckets(frozen, ttl), 0);
        assert_eq!(limiter.buckets.len(), 3);

        // Advancing `now` past the TTL makes every bucket idle and evictable,
        // bounding the map's growth instead of leaking an entry per client key.
        let later = frozen + ttl + Duration::from_secs(1);
        assert_eq!(limiter.sweep_idle_buckets(later, ttl), 3);
        assert_eq!(limiter.buckets.len(), 0);
    }

    #[test]
    fn rate_limit_key_is_the_token_principal_not_the_address_or_session() {
        // nw-907: same token+role -> same bucket regardless of peer IP.
        let ip1: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let ip2: std::net::IpAddr = "198.51.100.9".parse().unwrap();
        let a = http_client_rate_limit_key(Some("tok-a"), Some(ip1), false);
        assert_eq!(
            a,
            http_client_rate_limit_key(Some("tok-a"), Some(ip2), false)
        );
        assert_eq!(a, http_client_rate_limit_key(Some("tok-a"), None, false));
        // Different token or role -> different bucket.
        assert_ne!(a, http_client_rate_limit_key(Some("tok-b"), None, false));
        assert_ne!(a, http_client_rate_limit_key(Some("tok-a"), None, true));
        // The raw token and the peer address never appear in the key.
        assert!(!a.contains("tok-a") && !a.contains("203.0.113.7"), "{a}");
        assert!(a.starts_with("tok:query:"), "{a}");
        // Without a bearer the peer IP (else one shared bucket) is the identity.
        assert_eq!(
            http_client_rate_limit_key(None, Some(ip1), false),
            "ip:203.0.113.7"
        );
        assert_eq!(
            http_client_rate_limit_key(None, None, false),
            "anonymous-stateless"
        );
    }

    #[tokio::test]
    async fn initialize_returns_server_info() {
        let app = test_app();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}},
        });
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["id"], 1);
        assert_eq!(json["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(json["result"]["serverInfo"]["name"], SERVER_NAME);
    }

    #[tokio::test]
    async fn http_validates_jsonrpc_version_and_ids_before_dispatch() {
        for (body, expected_id) in [
            (
                json!({"jsonrpc": "1.0", "id": "version-id", "method": "ping"}),
                json!("version-id"),
            ),
            (
                json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
                Value::Null,
            ),
            (json!([]), Value::Null),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let response = test_app().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let response: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(response["error"]["code"], error_code::INVALID_REQUEST);
            assert_eq!(response["id"], expected_id);
        }

        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(
                br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#.as_slice(),
            ))
            .unwrap();
        let response = test_app().oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["id"], Value::Null);
        assert_eq!(response["result"], json!({}));

        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(
                br#"{"jsonrpc":"2.0","method":"ping"}"#.as_slice(),
            ))
            .unwrap();
        let response = test_app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            bytes.is_empty(),
            "HTTP notifications must have no JSON body"
        );

        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(
                br#"{"jsonrpc":"2.0","method":"tools/call","params":{}}"#.as_slice(),
            ))
            .unwrap();
        let response = test_app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["error"]["code"], error_code::INVALID_REQUEST);
        assert_eq!(response["id"], Value::Null);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("requires a correlated request id")
        );
    }

    #[tokio::test]
    async fn invalid_http_envelopes_are_authenticated_and_rate_limited_first() {
        let invalid = |bearer: Option<&str>| {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json");
            if let Some(bearer) = bearer {
                builder = builder.header("authorization", format!("Bearer {bearer}"));
            }
            builder
                .body(Body::from(
                    br#"{"jsonrpc":"1.0","id":"bad","method":"ping"}"#.as_slice(),
                ))
                .unwrap()
        };

        let response = test_auth_app().oneshot(invalid(None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = test_auth_app()
            .oneshot(invalid(Some("wrong-token")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let notification = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("authorization", "Bearer wrong-token")
            .body(Body::from(
                br#"{"jsonrpc":"2.0","method":"ping"}"#.as_slice(),
            ))
            .unwrap();
        let response = test_auth_app().oneshot(notification).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.is_empty(), "notification auth errors must be bodyless");

        let app = test_server_auth_app_with_limiter(1);
        let first = app
            .clone()
            .oneshot(invalid(Some("shared-query-token")))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let body = axum::body::to_bytes(first.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], error_code::INVALID_REQUEST);
        assert_eq!(body["id"], "bad");

        let second = app
            .oneshot(invalid(Some("shared-query-token")))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    fn ping_request(bearer: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            builder = builder.header("authorization", format!("Bearer {bearer}"));
        }
        builder
            .body(Body::from(
                br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.as_slice(),
            ))
            .unwrap()
    }

    /// nw-1107: the request that crosses the per-client limit is a 429 that
    /// tells the client when to retry.
    #[tokio::test]
    async fn rate_limit_429_carries_retry_after() {
        let app = test_server_app();
        for n in 1..=RATE_LIMIT_PER_MIN {
            let response = app.clone().oneshot(ping_request(None)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "request {n}");
        }
        let response = app.oneshot(ping_request(None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: u64 = response
            .headers()
            .get("retry-after")
            .expect("429 must carry Retry-After")
            .to_str()
            .unwrap()
            .parse()
            .expect("Retry-After is whole seconds");
        assert!((1..=60).contains(&retry), "{retry}");
    }

    /// nw-1107: failed authentication is counted against the peer, so a
    /// stream of wrong tokens is throttled instead of answered 401 forever.
    #[tokio::test]
    async fn failed_authentication_is_rate_limited_with_retry_after() {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let state = Arc::new(McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
            "shared-query-token".to_string(),
            Some("admin-token".to_string()),
        ));
        let app = router(state);
        let mut statuses = Vec::new();
        let mut last = None;
        for n in 0..200 {
            let response = app
                .clone()
                .oneshot(ping_request(Some(&format!("wrong-token-{n}"))))
                .await
                .unwrap();
            statuses.push(response.status());
            last = Some(response);
        }
        assert_eq!(statuses[0], StatusCode::UNAUTHORIZED);
        assert_eq!(statuses[199], StatusCode::TOO_MANY_REQUESTS, "{statuses:?}");
        let retry_after: u64 = last
            .unwrap()
            .headers()
            .get("retry-after")
            .expect("429 must carry Retry-After")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        // Real clock: 30-token bucket refilling 0.5/s, so 1 or 2 seconds.
        assert!((1..=2).contains(&retry_after), "{retry_after}");
        let unauthorized = statuses
            .iter()
            .filter(|s| **s == StatusCode::UNAUTHORIZED)
            .count();
        assert!(
            (1..200).contains(&unauthorized),
            "only the first failures answer 401, got {unauthorized}"
        );

        // A correct token from the same peer is not throttled by the failures.
        let ok = app
            .oneshot(ping_request(Some("shared-query-token")))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }

    fn ping_request_from(bearer: &str, peer: &str) -> Request<Body> {
        let mut request = ping_request(Some(bearer));
        let peer: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    }

    fn failure_throttled_app(limiter: nestweaver_schema::http_auth::AuthRateLimiter) -> Router {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
            "shared-query-token".to_string(),
            Some("admin-token".to_string()),
        );
        state.auth_failure_limiter = Arc::new(limiter);
        router(Arc::new(state))
    }

    /// nw-oy9s: two IPv6 peers in one /64 share one failure budget, so the
    /// 31st failure, sent from the second address, is refused. Before, each
    /// full address had its own bucket and the second address got a fresh 30.
    #[tokio::test]
    async fn failed_authentication_shares_a_budget_across_one_ipv6_64() {
        let app = failure_throttled_app(
            nestweaver_schema::http_auth::AuthRateLimiter::for_auth_failures(),
        );
        for n in 0..AUTH_FAILURE_LIMIT_PER_MIN {
            let response = app
                .clone()
                .oneshot(ping_request_from("wrong-token", "[2001:db8:1:2::1]:40000"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "failure {n}");
        }
        let response = app
            .oneshot(ping_request_from("wrong-token", "[2001:db8:1:2::2]:40001"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().get("retry-after").is_some());
    }

    /// nw-oy9s: an IPv4-mapped IPv6 peer and the plain IPv4 peer are one key.
    #[tokio::test]
    async fn failed_authentication_shares_a_budget_across_mapped_and_plain_ipv4() {
        let app = failure_throttled_app(
            nestweaver_schema::http_auth::AuthRateLimiter::for_auth_failures(),
        );
        for _ in 0..AUTH_FAILURE_LIMIT_PER_MIN {
            let response = app
                .clone()
                .oneshot(ping_request_from("wrong-token", "[::ffff:127.0.0.2]:40000"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let response = app
            .oneshot(ping_request_from("wrong-token", "127.0.0.2:40001"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    /// nw-oy9s: with the key cap set to 2, a third distinct peer is refused
    /// with 429 and the limiter still tracks only 2 keys. Before, every new
    /// address inserted a bucket.
    #[tokio::test]
    async fn failed_authentication_limiter_refuses_a_new_peer_when_full() {
        let limiter = Arc::new(nestweaver_schema::http_auth::AuthRateLimiter::new(
            AUTH_FAILURE_LIMIT_PER_MIN,
            2,
        ));
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
            "shared-query-token".to_string(),
            Some("admin-token".to_string()),
        );
        state.auth_failure_limiter = limiter.clone();
        let app = router(Arc::new(state));
        for peer in ["10.0.0.1:40000", "10.0.0.2:40000"] {
            let response = app
                .clone()
                .oneshot(ping_request_from("wrong-token", peer))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let response = app
            .oneshot(ping_request_from("wrong-token", "10.0.0.3:40000"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().get("retry-after").is_some());
        assert_eq!(limiter.tracked_keys(), 2);
    }

    /// nw-1107: the first refusal of the failure bucket (capacity 30, refill
    /// 0.5/s) asks for exactly 2 seconds; the 120/min bucket asks for 1.
    #[test]
    fn try_acquire_reports_exact_retry_after_seconds() {
        let frozen = Instant::now();
        let failures =
            HttpRateLimiter::new_with_clock(AUTH_FAILURE_LIMIT_PER_MIN, Arc::new(move || frozen));
        for _ in 0..AUTH_FAILURE_LIMIT_PER_MIN {
            assert_eq!(failures.try_acquire("peer"), Ok(()));
        }
        assert_eq!(failures.try_acquire("peer"), Err(2));

        let requests =
            HttpRateLimiter::new_with_clock(RATE_LIMIT_PER_MIN, Arc::new(move || frozen));
        for _ in 0..RATE_LIMIT_PER_MIN {
            assert_eq!(requests.try_acquire("peer"), Ok(()));
        }
        assert_eq!(requests.try_acquire("peer"), Err(1));
    }

    /// nw-1107: the per-session window's Retry-After is the time left in the
    /// fixed window, and a full window when the session is unknown.
    #[test]
    fn session_window_retry_after_is_the_time_left_in_the_window() {
        let sessions = McpSessions::new();
        let now = Instant::now();
        sessions.insert(
            "sid".to_string(),
            McpSession {
                id: "sid".to_string(),
                principal: SessionPrincipal::authenticated(None, false, false),
                active_requests: 0,
                created_at: now,
                last_active: now,
                request_count: RATE_LIMIT_PER_MIN,
                rate_window_start: now - Duration::from_secs(20),
            },
        );
        assert_eq!(
            session_window_retry_after(&sessions, "sid"),
            RATE_LIMIT_WINDOW_SECS - 20
        );
        assert_eq!(
            session_window_retry_after(&sessions, "missing"),
            RATE_LIMIT_WINDOW_SECS
        );
    }

    /// nw-1107: wrong-token `DELETE /mcp` requests are counted in the same
    /// failure bucket as `POST /mcp` and get 429 + Retry-After past the limit.
    #[tokio::test]
    async fn wrong_token_delete_mcp_is_counted_and_rate_limited() {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
            "shared-query-token".to_string(),
            Some("admin-token".to_string()),
        );
        let frozen = Instant::now();
        state.auth_failure_limiter = Arc::new(
            nestweaver_schema::http_auth::AuthRateLimiter::new_with_clock(
                AUTH_FAILURE_LIMIT_PER_MIN,
                nestweaver_schema::http_auth::AUTH_FAILURE_MAX_KEYS,
                Arc::new(move || frozen),
            ),
        );
        let app = router(Arc::new(state));
        let delete = |bearer: &str| {
            Request::builder()
                .method("DELETE")
                .uri("/mcp")
                .header("authorization", format!("Bearer {bearer}"))
                .header("mcp-session-id", "none")
                .body(Body::empty())
                .unwrap()
        };
        for n in 0..AUTH_FAILURE_LIMIT_PER_MIN {
            let response = app.clone().oneshot(delete("wrong-token")).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "failure {n}");
        }
        let response = app.clone().oneshot(delete("wrong-token")).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers().get("retry-after").map(|v| v.as_bytes()),
            Some(b"2".as_slice())
        );

        // POST failures draw on the same bucket.
        let response = app
            .clone()
            .oneshot(ping_request(Some("wrong-token")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        // A valid token never touches the failure bucket.
        let response = app.oneshot(delete("shared-query-token")).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// nw-1107: the documented per-minute figure for MCP equals the constant.
    #[test]
    fn documented_mcp_rate_limit_matches_the_constant() {
        let docs = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/server-mode.md"
        ))
        .expect("read docs/server-mode.md");
        let normalized = docs.split_whitespace().collect::<Vec<_>>().join(" ");
        let phrase = format!("share its {RATE_LIMIT_PER_MIN} requests/minute");
        assert!(
            normalized.contains(&phrase),
            "docs/server-mode.md must state \"{phrase}\" for the MCP query-token limit"
        );
    }

    #[tokio::test]
    async fn malformed_http_json_is_a_jsonrpc_parse_error() {
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(br#"{"jsonrpc":"2.0""#.as_slice()))
            .unwrap();
        let response = test_app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], error_code::PARSE_ERROR);
        assert_eq!(body["id"], Value::Null);
    }

    #[tokio::test]
    async fn tools_list_returns_tools_in_bounded_intact_pages() {
        let app = test_app();
        let expected = tools::tool_list(false, false)["tools"]
            .as_array()
            .unwrap()
            .clone();
        let mut actual = Vec::new();
        let mut cursor = None;
        for id in 2..100 {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor":c}));
            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":params})
                        .to_string(),
                ))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let parsed: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(parsed["id"], id);
            let result = &parsed["result"];
            assert!(
                serde_json::to_vec(result).unwrap().len() <= crate::output_budget::CATALOGUE_BYTES
            );
            let listed = result["tools"].as_array().unwrap();
            assert_eq!(
                listed.len(),
                expected.len(),
                "complete visible catalogue on first page"
            );
            actual.extend(listed.iter().cloned());
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
            assert!(!listed.is_empty());
        }
        assert_eq!(actual.len(), expected.len());
        for (wire, full) in actual.iter().zip(&expected) {
            tools::assert_wire_tool_contract(wire, full);
        }
    }

    #[tokio::test]
    async fn admin_token_is_accepted_for_mcp_http_query_auth() {
        for token in ["query-token", "admin-token"] {
            let app = test_auth_app();
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": token,
                "method": "tools/list",
            });
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();

            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(json["result"]["tools"].is_array(), "{json}");
        }
    }

    #[test]
    fn mutating_tool_timeout_message_does_not_claim_failure() {
        // nw-883: a mutation that outlives the timeout keeps running and may
        // commit; the message must say so rather than report a plain failure.
        let m = tool_timeout_message("brain_add_source", true);
        assert!(
            m.contains("NOT cancelled") && m.contains("may still complete"),
            "{m}"
        );
        assert!(!m.contains("query exceeded"), "{m}");
        let q = tool_timeout_message("impact", false);
        assert!(q.contains("query exceeded"), "{q}");
    }

    async fn call_tool_with_short_timeout(tool: &str, args: Value) -> String {
        // nw-883: drive the real `Err(_elapsed)` arm: the dispatch thread sleeps
        // past the (shortened) per-state deadline.
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            false,
            "query-token".to_string(),
            Some("admin-token".to_string()),
        );
        state.tool_timeout = Duration::from_millis(50);
        state.test_dispatch_delay = Some(Duration::from_millis(600));
        let app = router(Arc::new(state));
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args},
        });
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("authorization", "Bearer admin-token")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["result"]["isError"], true, "{json}");
        json["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[tokio::test]
    async fn mutating_tool_timeout_reports_still_running_through_the_http_arm() {
        let text =
            call_tool_with_short_timeout("brain_remove_source", serde_json::json!({"target": "x"}))
                .await;
        assert!(text.contains("NOT cancelled"), "{text}");
        assert!(text.contains("may still complete"), "{text}");
        assert!(!text.contains("query exceeded"), "{text}");
    }

    #[tokio::test]
    async fn read_only_tool_timeout_still_reports_a_plain_timeout_through_the_http_arm() {
        let text = call_tool_with_short_timeout("brain_status", serde_json::json!({})).await;
        assert!(text.contains("query exceeded"), "{text}");
        assert!(!text.contains("NOT cancelled"), "{text}");
    }

    #[tokio::test]
    async fn established_sessions_share_the_principal_rate_limit_budget() {
        // nw-907: two real sessions of the SAME bearer draw from one principal
        // bucket (capacity 1), so the second session's request is throttled.
        // Previously each session minted its own bucket, multiplying the budget.
        let app = test_server_auth_app_with_limiter(1);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/list",
        });

        let mut statuses = Vec::new();
        for sid in ["session-a", "session-b"] {
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", "Bearer shared-query-token")
                .header("mcp-session-id", sid)
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            statuses.push(app.clone().oneshot(req).await.unwrap().status());
        }
        assert_eq!(statuses[0], StatusCode::OK);
        assert_eq!(
            statuses[1],
            StatusCode::TOO_MANY_REQUESTS,
            "a second minted session must not get a fresh bucket for the same token"
        );
    }

    #[tokio::test]
    async fn rotating_session_id_on_initialize_does_not_mint_fresh_buckets() {
        // Capacity of 1: the same identity gets exactly one request before
        // being throttled. Rotating the mcp-session-id header across repeated
        // `initialize` calls must NOT escape the throttle — the old code keyed
        // on the client-supplied session id and minted a fresh full bucket each
        // time, so it never throttled.
        let app = test_server_auth_app_with_limiter(1);

        let mut statuses = Vec::new();
        for sid in ["rotating-1", "rotating-2"] {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
            "params": {"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}},
            });
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", "Bearer shared-query-token")
                .header("mcp-session-id", sid)
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();

            let resp = app.clone().oneshot(req).await.unwrap();
            statuses.push(resp.status());
        }

        assert_eq!(statuses[0], StatusCode::OK, "first initialize is allowed");
        assert_eq!(
            statuses[1],
            StatusCode::TOO_MANY_REQUESTS,
            "rotating the session id must not mint a fresh bucket — the identity stays throttled"
        );
    }

    #[tokio::test]
    async fn admin_token_bypasses_per_session_rate_limit() {
        // The admin bypass must cover the per-session limiter too — previously
        // only the client-IP limiter skipped admins, so an admin token still
        // got 429 at request RATE_LIMIT_PER_MIN+1 on one session. The gRPC
        // interceptor skips rate limiting for admins entirely; HTTP now
        // matches. Client-IP bucket capacity is 1000 so only the session
        // limiter can produce a 429 here.
        let app = test_server_auth_app_with_limiter(1000);
        let call = |token: &str, sid: &str, i: u64| {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": i,
                "method": "tools/list",
            });
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .header("mcp-session-id", sid)
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap()
        };

        // Bypassing rate limits never bypasses session ownership.
        let wrong_owner = app
            .clone()
            .oneshot(call("admin-token", "session-a", 0))
            .await
            .unwrap();
        assert_eq!(wrong_owner.status(), StatusCode::NOT_FOUND);

        // Admin: RATE_LIMIT_PER_MIN+1 requests on its own session, never a 429.
        for i in 0..=RATE_LIMIT_PER_MIN {
            let resp = app
                .clone()
                .oneshot(call("admin-token", "admin-session", i))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "admin request {} must bypass the session limiter",
                i + 1
            );
        }

        // Control: the query token IS throttled by the session limiter once it
        // crosses RATE_LIMIT_PER_MIN requests on its session.
        let mut last = StatusCode::OK;
        for i in 0..=RATE_LIMIT_PER_MIN {
            let resp = app
                .clone()
                .oneshot(call("shared-query-token", "session-b", i))
                .await
                .unwrap();
            last = resp.status();
            if last == StatusCode::TOO_MANY_REQUESTS {
                break;
            }
        }
        assert_eq!(
            last,
            StatusCode::TOO_MANY_REQUESTS,
            "query token must still hit the session limiter past RATE_LIMIT_PER_MIN"
        );
    }

    #[tokio::test]
    async fn malformed_brain_search_returns_in_band_schema_error_before_safeguards() {
        let app = test_server_app();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "tools/call",
            "params": {
                "name": "brain_search",
                "arguments": { "query": 17, "depth": MAX_DEPTH + 1 },
            },
        });
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();

        assert!(json.get("error").is_none(), "{json}");
        assert_eq!(json["result"]["isError"], serde_json::json!(true));
        let result = json["result"].to_string();
        assert!(result.contains("invalid arguments for tool"), "{result}");
        assert!(result.contains("/query"), "{result}");
    }

    #[tokio::test]
    async fn malformed_mutating_tools_return_in_band_schema_errors_before_authorization() {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true,
            "query-token".to_string(),
            Some("admin-token".to_string()),
        );
        state.read_only = true;
        let gate_cases = [
            (router(Arc::new(state)), "admin-token", "read-only"),
            (test_auth_app(), "query-token", "admin"),
        ];

        let malformed_calls = [
            ("brain_add_source", json!({ "path": 17 }), "/path"),
            ("brain_remove_source", json!({ "target": 17 }), "/target"),
            (
                "brain_memory_consolidate",
                json!({ "apply": "yes" }),
                "/apply",
            ),
            (
                "set_extension",
                json!({ "uid": 17, "key": "reviewed", "value": true }),
                "/uid",
            ),
            ("prune_stale", json!([]), "/"),
        ];

        for (tool, arguments, instance_path) in malformed_calls {
            for (app, token, gate) in &gate_cases {
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": tool,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments },
                });
                let req = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap();

                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{tool} before {gate} gate");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let json: Value = serde_json::from_slice(&bytes).unwrap();

                if !arguments.is_object() {
                    // The tools/call envelope requires an arguments object.
                    // Reject this core shape before either authorization gate;
                    // object-shaped tool schema failures remain in-band below.
                    assert_eq!(json["error"]["code"], error_code::INVALID_PARAMS);
                    assert_eq!(json["id"], tool);
                    assert!(
                        json["error"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("'arguments' must be an object")
                    );
                    assert!(json.get("result").is_none());
                    continue;
                }

                assert!(
                    json.get("error").is_none(),
                    "{tool} before {gate} gate: {json}"
                );
                assert_eq!(
                    json["result"]["isError"],
                    serde_json::json!(true),
                    "{tool} before {gate} gate: {json}"
                );
                let result = json["result"].to_string();
                assert!(
                    result.contains("invalid arguments for tool"),
                    "{tool} before {gate} gate: {result}"
                );
                assert!(
                    result.contains(instance_path),
                    "{tool} before {gate} gate must identify {instance_path}: {result}"
                );
            }
        }
    }

    /// A read-only snapshot replica must reject every mutating MCP tool over
    /// `tools/call` BEFORE dispatch — even when the caller presents the admin
    /// token — so the mutation never reaches the read-only store. This is the
    /// MCP-HTTP counterpart to the gRPC `ReadOnlyGuard`.
    #[tokio::test]
    async fn read_only_replica_rejects_mutating_mcp_tool_before_dispatch() {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = McpHttpState::with_auth(
            false,
            store,
            None,
            PathBuf::from("/tmp/test.lbug"),
            None,
            true, // server_mode
            "query-token".to_string(),
            Some("admin-token".to_string()),
        );
        state.read_only = true;
        let app = router(Arc::new(state));

        // Every mutating tool must be rejected, even with the admin token.
        for tool in MUTATING_TOOLS {
            let arguments = valid_mutating_arguments(tool);
            tools::validate_tool_arguments(tool, &arguments)
                .unwrap_or_else(|error| panic!("invalid test fixture for {tool}: {error}"));
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": tool,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments },
            });
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", "Bearer admin-token")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();

            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                json["error"]["code"],
                error_code::INVALID_REQUEST,
                "mutating tool {tool} on a read-only replica must return a JSON-RPC error: {json}"
            );
            let msg = json["error"]["message"].as_str().unwrap_or_default();
            assert!(
                msg.contains("read-only snapshot replica"),
                "mutating tool {tool} must be rejected as read-only (not dispatched): {json}"
            );
            // A dispatch would have produced a `result`, not an `error`.
            assert!(
                json.get("result").is_none(),
                "mutating tool {tool} must not reach dispatch on a read-only replica: {json}"
            );
        }
    }

    /// nw-888: `tools/list` on a replica advertises exactly the tools the
    /// call-time gate will accept: the full catalogue minus `MUTATING_TOOLS`,
    /// across every page, and the cursor from a filtered page round-trips.
    #[tokio::test]
    async fn read_only_replica_tools_list_omits_exactly_the_mutating_tools() {
        async fn listed_names(read_only: bool) -> (Vec<String>, usize) {
            let store = Arc::new(GraphStore::in_memory().unwrap());
            let mut state = McpHttpState::with_auth(
                false,
                store,
                None,
                PathBuf::from("/tmp/test.lbug"),
                None,
                true,
                "query-token".to_string(),
                Some("admin-token".to_string()),
            );
            state.read_only = read_only;
            let app = router(Arc::new(state));
            let mut names = Vec::new();
            let mut cursor: Option<String> = None;
            let mut pages = 0;
            for id in 2..100 {
                let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor": c}));
                let request = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer query-token")
                    .body(Body::from(
                        json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":params})
                            .to_string(),
                    ))
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let parsed: Value = serde_json::from_slice(&bytes).unwrap();
                assert!(parsed.get("error").is_none(), "{parsed}");
                pages += 1;
                names.extend(
                    parsed["result"]["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|tool| tool["name"].as_str().unwrap().to_string()),
                );
                cursor = parsed["result"]
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            (names, pages)
        }

        let (full, _) = listed_names(false).await;
        let (replica, _) = listed_names(true).await;
        for tool in MUTATING_TOOLS {
            assert!(full.iter().any(|name| name == tool), "control lists {tool}");
            assert!(
                !replica.iter().any(|name| name == tool),
                "a replica must not advertise {tool}"
            );
        }
        let expected: Vec<&String> = full
            .iter()
            .filter(|name| !MUTATING_TOOLS.contains(&name.as_str()))
            .collect();
        assert_eq!(replica.iter().collect::<Vec<_>>(), expected);
        assert!(replica.iter().any(|name| name == "brain_search"));
    }

    #[tokio::test]
    async fn unknown_method_returns_error() {
        let app = test_app();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "no/such/method",
        });
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["id"], 3);
        assert_eq!(json["error"]["code"], error_code::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_session_id_rejected() {
        let app = test_app();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
        });
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("mcp-session-id", "nonexistent-session-id")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["id"], 4);
        assert_eq!(json["error"]["code"], error_code::INVALID_REQUEST);
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("re-initialize"),
        );
    }
}

#[cfg(test)]
mod admission_regression_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn post(
        app: Router,
        raw: String,
        token: Option<&str>,
        session: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = app
            .oneshot(request.body(Body::from(raw)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            },
        )
    }

    #[tokio::test]
    async fn standalone_status_keeps_explicit_null_daemon_observation() {
        let dir = tempfile::tempdir().unwrap();
        let state = McpHttpState::new(
            true,
            Arc::new(GraphStore::in_memory().unwrap()),
            None,
            dir.path().join("standalone.lbug"),
            None,
            true,
        );
        assert!(state.brain_status_provider.is_none());
        let body = json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":"brain_status","arguments":{}}
        });
        let (status, value) = post(router(Arc::new(state)), body.to_string(), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(value["result"]["isError"], true, "{value}");
        let payload: Value =
            serde_json::from_str(value["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload.get("status_observation"), Some(&Value::Null));
        assert_eq!(payload["notes"], 0);
    }

    #[tokio::test]
    async fn daemon_status_provider_keeps_http_auth_rate_schema_policy_and_envelope() {
        let calls = Arc::new(AtomicU32::new(0));
        let counted = calls.clone();
        let provider: BrainStatusProvider = Arc::new(move |_args, identity, profile| {
            let counted = counted.clone();
            Box::pin(async move {
                assert_eq!(profile, nestweaver_schema::ToolDeliveryProfile::BoundedMcp);
                assert!(matches!(
                    identity,
                    nestweaver_engine::authz::Identity::Admin
                        | nestweaver_engine::authz::Identity::Token(_)
                ));
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"notes":7}))
            })
        });
        let make_state = || {
            let mut state = McpHttpState::with_auth(
                true,
                Arc::new(GraphStore::in_memory().unwrap()),
                None,
                PathBuf::from("/tmp/provider-unopened.lbug"),
                None,
                true,
                "query-token".into(),
                Some("admin-token".into()),
            );
            state.client_rate_limiter = Arc::new(HttpRateLimiter::new(1));
            state.brain_status_provider = Some(provider.clone());
            state
        };
        let app = router(Arc::new(make_state()));
        let raw = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"brain_status","arguments":{}}}).to_string();
        let (status, _) = post(app.clone(), raw.clone(), Some("wrong-token"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (_, malformed) = post(app.clone(), json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"brain_status","arguments":[]}}).to_string(), Some("admin-token"), None).await;
        assert!(malformed.get("error").is_some() || malformed["result"]["isError"] == true);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let (status, value) = post(app.clone(), raw.clone(), Some("query-token"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(value["result"]["isError"], true, "{value}");
        let payload: Value =
            serde_json::from_str(value["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["notes"], 7);
        assert_eq!(payload["_meta"]["sources"], json!(["daemon"]));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (status, _) = post(app.clone(), raw.clone(), Some("query-token"), None).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (status, _) = post(app, raw.clone(), Some("admin-token"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let mut scoped = make_state();
        scoped.permission_source =
            Arc::new(nestweaver_engine::authz::StaticConfigPermissionSource::new(
                std::collections::HashMap::from([(
                    "query-token".into(),
                    vec!["github.com/example/*".into()],
                )]),
            ));
        let (_, refused) = post(router(Arc::new(scoped)), raw, Some("query-token"), None).await;
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "restricted policy must refuse before provider invocation"
        );
    }

    #[tokio::test]
    async fn http_rejects_lossy_ids_method_shapes_and_notification_mutation_before_dispatch() {
        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(McpHttpState::new(
            false,
            Arc::new(GraphStore::in_memory().unwrap()),
            None,
            temp.path().join("test.lbug"),
            None,
            false,
        ));
        let app = router(state);
        for (raw, code) in [
            (
                r#"{"jsonrpc":"2.0","id":1234567890123456789012345678901234567890,"method":"ping"}"#,
                -32600,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":[]}"#,
                -32602,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"cursor":7}}"#,
                -32602,
            ),
            (
                r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"set_extension","arguments":{"uid":"test","key":"must-not-write","value":true}}}"#,
                -32600,
            ),
        ] {
            let (_, result) = post(app.clone(), raw.into(), None, None).await;
            assert_eq!(result["error"]["code"], code, "{result}");
        }
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            0,
            "notification mutated an extension sidecar"
        );
    }

    #[tokio::test]
    async fn http_cancellation_is_scoped_to_session_and_authenticated_role() {
        let state = Arc::new(McpHttpState::with_auth(
            false,
            Arc::new(GraphStore::in_memory().unwrap()),
            None,
            PathBuf::from("unused"),
            None,
            false,
            "query".into(),
            Some("admin".into()),
        ));
        let now = Instant::now();
        for sid in ["first", "second"] {
            state.sessions.insert(
                sid.into(),
                McpSession {
                    id: sid.into(),
                    principal: SessionPrincipal::authenticated(Some("query"), false, true),
                    active_requests: 0,
                    created_at: now,
                    last_active: now,
                    request_count: 0,
                    rate_window_start: now,
                },
            );
        }
        let first = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let admin = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let query_owner = SessionPrincipal::authenticated(Some("query"), false, true);
        let admin_owner = SessionPrincipal::authenticated(Some("admin"), true, true);
        state.in_flight.insert(
            format!("{}1", query_owner.cancellation_prefix("first")),
            first.clone(),
        );
        state.in_flight.insert(
            format!("{}1", query_owner.cancellation_prefix("second")),
            second.clone(),
        );
        state.in_flight.insert(
            format!("{}1", admin_owner.cancellation_prefix("first")),
            admin.clone(),
        );
        let cancel =
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}})
                .to_string();
        let app = router(state);
        let (status, _) = post(app.clone(), cancel.clone(), Some("query"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            !first.load(Ordering::Acquire),
            "stateless cancellation guessed an owner"
        );
        let (status, _) = post(app, cancel, Some("query"), Some("first")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(first.load(Ordering::Acquire));
        assert!(!second.load(Ordering::Acquire));
        assert!(!admin.load(Ordering::Acquire));
    }
    #[cfg(feature = "daemon")]
    #[tokio::test]
    async fn http_cancellation_interrupts_the_post_local_federation_stage() {
        // A real loopback TCP peer accepts the upstream connection but never
        // answers its handshake. Seeing accept proves local dispatch finished
        // and the handler reached federation; no throughput/sleep guess does.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            accepted_tx.send(()).unwrap();
            let _ = release_rx.await;
        });
        let config: nestweaver_engine::InstanceConfig = toml::from_str(&format!(
            r#"
instance_id="http-cancel-test"
[snapshot_storage]
backend="local"
path="unused"
[workspace]
backend="local"
path="unused"
[inference]
endpoint="http://127.0.0.1:1"
embedding_model="unused"
summary_model="unused"
[git]
credential_method="gh"
[[upstream]]
name="blocked"
url="http://{address}"
mode="primary"
timeout="60s"
"#
        ))
        .unwrap();
        let mut state = McpHttpState::new(
            false,
            Arc::new(GraphStore::in_memory().unwrap()),
            None,
            PathBuf::from("unused"),
            None,
            false,
        );
        state.federation = crate::federation::FederationState::from_instance_config(&config);
        let now = Instant::now();
        state.sessions.insert(
            "session".into(),
            McpSession {
                id: "session".into(),
                principal: SessionPrincipal::authenticated(None, false, false),
                active_requests: 0,
                created_at: now,
                last_active: now,
                request_count: 0,
                rate_window_start: now,
            },
        );
        let app = router(Arc::new(state));
        let request_app = app.clone();
        let request = tokio::spawn(async move {
            post(request_app, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"blast_radius","arguments":{"changed_files":["missing.rs"]}}}).to_string(), None, Some("session")).await
        });
        tokio::time::timeout(Duration::from_secs(5), accepted_rx)
            .await
            .expect("handler never reached upstream stage")
            .unwrap();
        let (status, _) = post(
            app,
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}})
                .to_string(),
            None,
            Some("session"),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, body) = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("cancel waited for blocked upstream")
            .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body, Value::Null);
        let _ = release_tx.send(());
        peer.await.unwrap();
    }
}

#[cfg(test)]
mod session_ownership_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::collections::HashSet;
    use tower::ServiceExt;

    fn state(auth: bool, total: usize, per_principal: usize) -> Arc<McpHttpState> {
        let store = Arc::new(GraphStore::in_memory().unwrap());
        let mut state = if auth {
            McpHttpState::with_auth(
                false,
                store,
                None,
                "unused-session-fixture".into(),
                None,
                true,
                "query-token".into(),
                Some("admin-token".into()),
            )
        } else {
            McpHttpState::new(
                false,
                store,
                None,
                "unused-session-fixture".into(),
                None,
                false,
            )
        };
        state.sessions = Arc::new(McpSessions {
            entries: Mutex::new(HashMap::new()),
            max_sessions: total,
            max_per_principal: per_principal,
        });
        Arc::new(state)
    }

    async fn send(
        app: Router,
        method: &str,
        bearer: Option<&str>,
        session: Option<&str>,
        body: Value,
    ) -> (StatusCode, Option<String>, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri("/mcp")
            .header("content-type", "application/json");
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(id) = session {
            request = request.header("mcp-session-id", id);
        }
        let response = app
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let session = response
            .headers()
            .get("mcp-session-id")
            .map(|id| id.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, session, body)
    }

    fn initialize() -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":PROTOCOL_VERSION,"capabilities":{},
                "clientInfo":{"name":"session-regression","version":"1"}}})
    }

    fn ping() -> Value {
        json!({"jsonrpc":"2.0","id":2,"method":"ping"})
    }

    #[tokio::test]
    async fn session_owner_precedes_activity_cancellation_and_termination() {
        let state = state(true, 4, 2);
        let app = router(state.clone());
        let (status, id, _) =
            send(app.clone(), "POST", Some("admin-token"), None, initialize()).await;
        assert_eq!(status, StatusCode::OK);
        let id = id.unwrap();
        let before = state.sessions.get(&id).unwrap();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.in_flight.insert(
            format!("{}7", before.principal.cancellation_prefix(&id)),
            cancel.clone(),
        );

        let unauthorized = send(app.clone(), "POST", Some("query-token"), Some(&id), ping()).await;
        let unknown = send(
            app.clone(),
            "POST",
            Some("query-token"),
            Some("unknown"),
            ping(),
        )
        .await;
        assert_eq!(
            unauthorized, unknown,
            "ownership refusal disclosed session existence"
        );
        assert_eq!(unauthorized.0, StatusCode::NOT_FOUND);
        assert!(unauthorized.2.get("error").is_some());
        assert_eq!(
            state.sessions.get(&id).unwrap().last_active,
            before.last_active
        );
        assert_eq!(
            state.sessions.get(&id).unwrap().request_count,
            before.request_count
        );
        let notification =
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}});
        let refused = send(
            app.clone(),
            "POST",
            Some("query-token"),
            Some(&id),
            notification,
        )
        .await;
        assert_eq!(refused.0, StatusCode::NOT_FOUND);
        assert_eq!(refused.2, Value::Null);
        assert!(!cancel.load(Ordering::Acquire));
        assert_eq!(
            send(
                app.clone(),
                "DELETE",
                Some("query-token"),
                Some(&id),
                Value::Null
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(app.clone(), "DELETE", None, Some(&id), Value::Null)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(
                app.clone(),
                "DELETE",
                Some("admin-token"),
                None,
                Value::Null
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 1);

        assert_eq!(
            send(app.clone(), "POST", Some("admin-token"), Some(&id), ping())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            send(
                app.clone(),
                "DELETE",
                Some("admin-token"),
                Some(&id),
                Value::Null
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 0);
        assert!(
            !cancel.load(Ordering::Acquire),
            "termination cancelled an admitted worker"
        );
        assert_eq!(
            send(app.clone(), "POST", Some("admin-token"), Some(&id), ping())
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let (status, replacement, _) =
            send(app, "POST", Some("admin-token"), None, initialize()).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(replacement.as_deref(), Some(id.as_str()));
    }

    #[tokio::test]
    async fn session_owner_includes_token_fingerprint_and_not_just_role() {
        let original = state(true, 4, 2);
        let (status, id, _) = send(
            router(original.clone()),
            "POST",
            Some("query-token"),
            None,
            initialize(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = id.unwrap();
        let owner = original.sessions.get(&id).unwrap();
        assert!(!format!("{owner:?}").contains("query-token"));
        let mut rotated = McpHttpState::with_auth(
            false,
            original.store.clone(),
            None,
            "unused-session-fixture".into(),
            None,
            true,
            "new-query-token".into(),
            Some("admin-token".into()),
        );
        rotated.sessions = original.sessions.clone();
        rotated.mcp_session_gauge = original.mcp_session_gauge.clone();
        assert_eq!(
            send(
                router(Arc::new(rotated)),
                "POST",
                Some("new-query-token"),
                Some(&id),
                ping()
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            original.sessions.get(&id).unwrap().request_count,
            owner.request_count
        );
        assert_eq!(
            send(
                router(original),
                "POST",
                Some("query-token"),
                Some(&id),
                ping()
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn global_and_principal_capacity_include_admin_and_preserve_incumbents() {
        let state = state(true, 3, 2);
        let app = router(state.clone());
        let mut ids = Vec::new();
        for _ in 0..2 {
            let (status, id, _) =
                send(app.clone(), "POST", Some("admin-token"), None, initialize()).await;
            assert_eq!(status, StatusCode::OK);
            ids.push(id.unwrap());
        }
        let refused = send(app.clone(), "POST", Some("admin-token"), None, initialize()).await;
        assert_eq!(refused.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(refused.1.is_none());
        assert!(
            refused.2["error"]["message"]
                .as_str()
                .unwrap()
                .contains("session capacity")
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 2);
        assert_eq!(
            send(app.clone(), "POST", Some("query-token"), None, initialize())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            send(app.clone(), "POST", Some("query-token"), None, initialize())
                .await
                .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 3);
        assert!(ids.iter().all(|id| state.sessions.get(id).is_some()));
        assert_eq!(
            send(
                app.clone(),
                "DELETE",
                Some("admin-token"),
                Some(&ids[0]),
                Value::Null
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 2);
        assert_eq!(
            send(app, "POST", Some("admin-token"), None, initialize())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_initialization_cannot_overbook_capacity() {
        // One principal hits its own cap; two admitted principals contend for
        // the global cap. Both exercise real concurrent HTTP initialization.
        for (total, per_principal, two_principals) in [(8, 3, false), (3, 2, true)] {
            let state = state(true, total, per_principal);
            let app = router(state.clone());
            let barrier = Arc::new(tokio::sync::Barrier::new(32));
            let mut tasks = tokio::task::JoinSet::new();
            for i in 0..32 {
                let app = app.clone();
                let barrier = barrier.clone();
                tasks.spawn(async move {
                    barrier.wait().await;
                    let token = if two_principals && i % 2 == 0 {
                        "query-token"
                    } else {
                        "admin-token"
                    };
                    send(app, "POST", Some(token), None, initialize()).await
                });
            }
            let mut ids = HashSet::new();
            while let Some(result) = tasks.join_next().await {
                let (status, id, body) = result.unwrap();
                if status == StatusCode::OK {
                    assert!(ids.insert(id.unwrap()));
                } else {
                    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
                    assert!(id.is_none());
                }
            }
            assert_eq!(ids.len(), 3);
            assert_eq!(state.sessions.len(), 3);
            assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 3);
            let entries = state.sessions.entries.lock().unwrap();
            let mut counts = HashMap::new();
            for session in entries.values() {
                *counts.entry(session.principal.0.clone()).or_insert(0) += 1;
            }
            assert!(counts.values().all(|count| *count <= per_principal));
        }
    }

    #[tokio::test]
    async fn anonymous_namespace_ignores_unverified_bearers_and_sessionless_posts_still_work() {
        let state = state(false, 4, 1);
        let app = router(state.clone());
        let (status, id, _) = send(
            app.clone(),
            "POST",
            Some("unverified-a"),
            None,
            initialize(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = id.unwrap();
        assert_eq!(state.sessions.get(&id).unwrap().principal.0, "anonymous");
        assert_eq!(
            send(app.clone(), "POST", Some("unverified-b"), Some(&id), ping())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            send(
                app.clone(),
                "POST",
                Some("unverified-b"),
                None,
                initialize()
            )
            .await
            .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            send(app, "POST", None, None, ping()).await.0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn expired_session_refuses_before_dispatch_and_releases_capacity_without_a_sweep_tick() {
        let state = state(true, 1, 1);
        let app = router(state.clone());
        let (_, id, _) = send(app.clone(), "POST", Some("admin-token"), None, initialize()).await;
        let id = id.unwrap();
        state
            .sessions
            .entries
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .last_active = Instant::now() - Duration::from_secs(SESSION_TTL_SECS + 1);
        let result = send(app.clone(), "POST", Some("admin-token"), Some(&id), ping()).await;
        assert_eq!(result.0, StatusCode::NOT_FOUND);
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 0);
        assert_eq!(
            send(app, "POST", Some("admin-token"), None, initialize())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn sweeper_and_admission_preserve_an_active_session_then_reclaim_idle_capacity() {
        let state = state(true, 1, 1);
        let principal = SessionPrincipal::authenticated(Some("admin-token"), true, true);
        let id = state
            .sessions
            .initialize(principal.clone(), &state.mcp_session_gauge)
            .unwrap();
        let active = state
            .sessions
            .admit(&id, &principal, &state.mcp_session_gauge)
            .unwrap();
        state
            .sessions
            .entries
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .last_active = Instant::now() - Duration::from_secs(SESSION_TTL_SECS + 1);
        state
            .sessions
            .sweep_idle(Instant::now(), &state.mcp_session_gauge);
        assert_eq!(state.sessions.len(), 1);
        assert!(
            state
                .sessions
                .initialize(principal.clone(), &state.mcp_session_gauge)
                .is_none()
        );
        drop(active);
        assert!(
            state
                .sessions
                .admit(&id, &principal, &state.mcp_session_gauge)
                .is_some(),
            "request completion must start a fresh idle interval"
        );
        state
            .sessions
            .entries
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .last_active = Instant::now() - Duration::from_secs(SESSION_TTL_SECS + 1);
        state
            .sessions
            .sweep_idle(Instant::now(), &state.mcp_session_gauge);
        assert!(state.sessions.is_empty());
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 0);
        assert!(
            state
                .sessions
                .initialize(principal, &state.mcp_session_gauge)
                .is_some()
        );
    }

    #[tokio::test]
    async fn explicit_close_does_not_abort_an_already_admitted_worker() {
        let mut state = Arc::try_unwrap(state(true, 2, 2)).ok().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let provider_entered = entered.clone();
        let provider_release = release.clone();
        state.brain_status_provider = Some(Arc::new(move |_args, _identity, _delivery| {
            let entered = provider_entered.clone();
            let release = provider_release.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(json!({"counts_complete":true,"status":"owned-worker-completed"}))
            })
        }));
        let state = Arc::new(state);
        let app = router(state.clone());
        let (_, id, _) = send(app.clone(), "POST", Some("admin-token"), None, initialize()).await;
        let id = id.unwrap();
        let request_app = app.clone();
        let request_id = id.clone();
        let request = tokio::spawn(async move {
            send(request_app, "POST", Some("admin-token"), Some(&request_id),
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"brain_status","arguments":{}}})).await
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert_eq!(state.sessions.get(&id).unwrap().active_requests, 1);
        assert_eq!(
            send(app, "DELETE", Some("admin-token"), Some(&id), Value::Null)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert!(state.sessions.is_empty());
        assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 0);
        assert!(
            !request.is_finished(),
            "closing a session aborted its existing worker"
        );
        release.notify_one();
        let (status, _, body) = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(body.get("result").is_some(), "{body}");
    }
}

#[cfg(test)]
mod session_worker_lifetime_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[derive(Default)]
    struct DispatchGate {
        entered: tokio::sync::Notify,
        released: Mutex<bool>,
        release: std::sync::Condvar,
    }

    impl DispatchGate {
        fn block(&self) {
            self.entered.notify_one();
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.release.wait(released).unwrap();
            }
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.release.notify_all();
        }
    }

    struct ReleaseOnDrop(Arc<DispatchGate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_and_disconnect_retain_session_until_blocking_worker_really_finishes() {
        for disconnect in [false, true] {
            let mut state = McpHttpState::new(
                false,
                Arc::new(GraphStore::in_memory().unwrap()),
                None,
                "unused-session-fixture".into(),
                None,
                false,
            );
            state.tool_timeout = if disconnect {
                Duration::from_secs(60)
            } else {
                Duration::from_millis(20)
            };
            let gate = Arc::new(DispatchGate::default());
            let _release_on_drop = ReleaseOnDrop(gate.clone());
            let dispatch_gate = gate.clone();
            state.test_dispatch_hook = Some(Arc::new(move || dispatch_gate.block()));
            let state = Arc::new(state);
            let principal = SessionPrincipal::authenticated(None, false, false);
            let id = state
                .sessions
                .initialize(principal, &state.mcp_session_gauge)
                .unwrap();
            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("mcp-session-id", &id)
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"brain_status","arguments":{}}})
                    .to_string(),
                ))
                .unwrap();
            let app = router(state.clone());
            let pending = tokio::spawn(async move { app.oneshot(request).await.unwrap() });
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .unwrap();
            if disconnect {
                pending.abort();
                assert!(pending.await.unwrap_err().is_cancelled());
            } else {
                let response = tokio::time::timeout(Duration::from_secs(5), pending)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["result"]["isError"], true, "{body}");
            }
            // The HTTP waiter is gone but the actual blocking worker is still
            // inside our gate. Idle expiry cannot reclaim its session.
            state
                .sessions
                .entries
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap()
                .last_active = Instant::now() - Duration::from_secs(SESSION_TTL_SECS + 1);
            state
                .sessions
                .sweep_idle(Instant::now(), &state.mcp_session_gauge);
            assert_eq!(state.sessions.get(&id).unwrap().active_requests, 1);
            assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 1);
            gate.release();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if state.sessions.get(&id).unwrap().active_requests == 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            state
                .sessions
                .entries
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap()
                .last_active = Instant::now() - Duration::from_secs(SESSION_TTL_SECS + 1);
            state
                .sessions
                .sweep_idle(Instant::now(), &state.mcp_session_gauge);
            assert!(state.sessions.is_empty());
            assert_eq!(state.mcp_session_gauge.load(Ordering::Relaxed), 0);
        }
    }
}
