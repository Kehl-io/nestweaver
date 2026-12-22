use axum::http::header;
use axum::response::IntoResponse;
use prometheus::{
    HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry,
    TextEncoder,
};
use std::sync::LazyLock;

/// Global metrics registry. Using a dedicated registry avoids conflicts with
/// any default-registry usage elsewhere in the process.
pub static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);

// ── Repo status ──────────────────────────────────────────────────────────

pub static REPOS_TOTAL: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let g = IntGaugeVec::new(
        Opts::new("nestweaver_repos_total", "Number of repos by status"),
        &["status"],
    )
    .unwrap();
    REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

// ── Index queue ──────────────────────────────────────────────────────────

pub static QUEUE_DEPTH: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let g = IntGaugeVec::new(
        Opts::new(
            "nestweaver_index_queue_depth",
            "Job queue depth by priority",
        ),
        &["priority"],
    )
    .unwrap();
    REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

// ── Index jobs ───────────────────────────────────────────────────────────

pub static JOBS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let c = IntCounterVec::new(
        Opts::new("nestweaver_index_jobs_total", "Total index jobs by result"),
        &["result"],
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

pub static JOB_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    let h = HistogramVec::new(
        HistogramOpts::new(
            "nestweaver_index_job_duration_seconds",
            "Index job duration",
        )
        .buckets(vec![0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0]),
        &[],
    )
    .unwrap();
    REGISTRY.register(Box::new(h.clone())).unwrap();
    h
});

// ── Webhooks ─────────────────────────────────────────────────────────────

pub static WEBHOOKS_RECEIVED: LazyLock<IntCounter> = LazyLock::new(|| {
    let c = IntCounter::new(
        "nestweaver_webhooks_received_total",
        "Total webhooks received",
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

pub static WEBHOOK_SIG_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    let c = IntCounter::new(
        "nestweaver_webhook_signature_failures_total",
        "Total webhook signature verification failures",
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

// ── Polling ──────────────────────────────────────────────────────────────

pub static POLL_CHECKS: LazyLock<IntCounter> = LazyLock::new(|| {
    let c = IntCounter::new(
        "nestweaver_poll_checks_total",
        "Total poll checks performed",
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

pub static POLL_CHANGES_DETECTED: LazyLock<IntCounter> = LazyLock::new(|| {
    let c = IntCounter::new(
        "nestweaver_poll_changes_detected_total",
        "Total poll checks that detected changes",
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

// ── Connections ──────────────────────────────────────────────────────────

pub static GRPC_CONNECTIONS: LazyLock<IntGauge> = LazyLock::new(|| {
    let g = IntGauge::new(
        "nestweaver_grpc_connections_active",
        "Active gRPC connections",
    )
    .unwrap();
    REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

pub static MCP_SESSIONS: LazyLock<IntGauge> = LazyLock::new(|| {
    let g = IntGauge::new("nestweaver_mcp_sessions_active", "Active MCP sessions").unwrap();
    REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

pub static ACTIVE_READS: LazyLock<IntGauge> = LazyLock::new(|| {
    let g = IntGauge::new("nestweaver_active_reads", "Active read operations").unwrap();
    REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

pub static ACTIVE_WRITES: LazyLock<IntGauge> = LazyLock::new(|| {
    let g = IntGauge::new("nestweaver_active_writes", "Active write operations").unwrap();
    REGISTRY.register(Box::new(g.clone())).unwrap();
    g
});

// ── Queries ──────────────────────────────────────────────────────────────

pub static QUERY_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    let h = HistogramVec::new(
        HistogramOpts::new(
            "nestweaver_query_duration_seconds",
            "Query duration by tool",
        )
        .buckets(vec![0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0]),
        &["tool"],
    )
    .unwrap();
    REGISTRY.register(Box::new(h.clone())).unwrap();
    h
});

pub static SLOW_QUERIES: LazyLock<IntCounter> = LazyLock::new(|| {
    let c = IntCounter::new(
        "nestweaver_slow_queries_total",
        "Total queries exceeding 80% of timeout",
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

pub static QUERY_ERRORS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let c = IntCounterVec::new(
        Opts::new(
            "nestweaver_query_errors_total",
            "Total query errors by tool",
        ),
        &["tool"],
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

// ── gRPC requests ────────────────────────────────────────────────────────

pub static GRPC_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let c = IntCounterVec::new(
        Opts::new(
            "nestweaver_grpc_requests_total",
            "Total gRPC requests by method",
        ),
        &["method"],
    )
    .unwrap();
    REGISTRY.register(Box::new(c.clone())).unwrap();
    c
});

// ── Handler ──────────────────────────────────────────────────────────────

/// Initialize all metrics by touching the lazy statics. Call once at server
/// startup so the `/metrics` endpoint always shows the full set of metric
/// names, even before any events occur.
pub fn init_metrics() {
    let _ = &*REPOS_TOTAL;
    let _ = &*QUEUE_DEPTH;
    let _ = &*JOBS_TOTAL;
    let _ = &*JOB_DURATION;
    let _ = &*WEBHOOKS_RECEIVED;
    let _ = &*WEBHOOK_SIG_FAILURES;
    let _ = &*POLL_CHECKS;
    let _ = &*POLL_CHANGES_DETECTED;
    let _ = &*GRPC_CONNECTIONS;
    let _ = &*MCP_SESSIONS;
    let _ = &*ACTIVE_READS;
    let _ = &*ACTIVE_WRITES;
    let _ = &*QUERY_DURATION;
    let _ = &*SLOW_QUERIES;
    let _ = &*QUERY_ERRORS;
    let _ = &*GRPC_REQUESTS;

    REPOS_TOTAL.with_label_values(&["indexed"]).set(0);
    QUEUE_DEPTH.with_label_values(&["total"]).set(0);
    JOBS_TOTAL.with_label_values(&["succeeded"]);
    JOBS_TOTAL.with_label_values(&["failed"]);
    JOBS_TOTAL.with_label_values(&["dead_letter"]);
    JOBS_TOTAL.with_label_values(&["cancelled"]);
    JOB_DURATION.with_label_values(&[] as &[&str]);
    QUERY_ERRORS.with_label_values(&["unknown"]);
    GRPC_REQUESTS.with_label_values(&["unknown"]);
}

/// Render the Prometheus text-format body from the shared registry.
fn render_metrics() -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let metric_families = REGISTRY.gather();
    let mut buffer = String::new();
    encoder.encode_utf8(&metric_families, &mut buffer).unwrap();
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        buffer,
    )
}

/// Prometheus text-format endpoint. No auth. Mount this ONLY on a loopback /
/// admin-port listener where network-level access control restricts scrapers
/// (e.g. the local UI server); the network-facing MCP listener must use
/// [`metrics_authenticated`] instead — see S.5.
pub async fn metrics_handler() -> impl IntoResponse {
    render_metrics()
}

/// Bearer tokens accepted by the authenticated `/metrics` route. `None`
/// `auth_token` means auth is not configured (loopback dev) and the endpoint
/// stays open for local scrape convenience when authorization policy is disabled.
#[derive(Clone)]
pub struct MetricsAuthState {
    pub auth_token: Option<String>,
    pub admin_token: Option<String>,
    pub permission_source: std::sync::Arc<dyn nestweaver_engine::authz::PermissionSource>,
    /// The server's one failed-authentication limiter, shared with `/mcp`,
    /// `/admin/api` and gRPC (nw-oy9s). `None` keeps the plain 401.
    pub auth_failure_limiter: Option<std::sync::Arc<nestweaver_schema::http_auth::AuthRateLimiter>>,
}

/// Authenticated Prometheus endpoint on the MCP listener. Query credentials
/// may scrape only when authorization policy is disabled. With an enabled
/// policy, the full registry is reserved for the authenticated administrator.
pub async fn metrics_authenticated(
    axum::extract::State(auth): axum::extract::State<MetricsAuthState>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    use subtle::ConstantTimeEq;

    let provided = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(nestweaver_schema::http_auth::bearer_token);
    let matches = |expected: &Option<String>| {
        provided
            .zip(expected.as_deref())
            .is_some_and(|(token, expected)| {
                bool::from(token.as_bytes().ct_eq(expected.as_bytes()))
            })
    };
    let admin_match = matches(&auth.admin_token);
    let query_match = matches(&auth.auth_token);
    let policy_enabled = auth.permission_source.is_enabled();

    if auth.auth_token.is_some() || auth.admin_token.is_some() {
        let ok = query_match || admin_match;
        if !ok {
            // nw-oy9s: a wrong bearer counts against the peer's shared
            // failed-authentication budget, keyed by the direct TCP peer.
            let peer = request
                .extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0.ip());
            if let Some(retry_after) = auth
                .auth_failure_limiter
                .as_ref()
                .and_then(|limiter| limiter.record_failure(peer))
            {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, retry_after.to_string())],
                    "too many failed authentication attempts",
                )
                    .into_response();
            }
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                "unauthorized: valid Bearer token required",
            )
                .into_response();
        }
    }

    if policy_enabled && !admin_match {
        return (axum::http::StatusCode::FORBIDDEN, "admin token required").into_response();
    }

    render_metrics().into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    fn app(auth_token: Option<&str>, admin_token: Option<&str>) -> Router {
        policy_app(auth_token, admin_token, disabled_source())
    }

    fn disabled_source() -> std::sync::Arc<dyn nestweaver_engine::authz::PermissionSource> {
        std::sync::Arc::new(nestweaver_engine::authz::StaticConfigPermissionSource::new(
            Default::default(),
        ))
    }

    fn policy_app(
        auth_token: Option<&str>,
        admin_token: Option<&str>,
        permission_source: std::sync::Arc<dyn nestweaver_engine::authz::PermissionSource>,
    ) -> Router {
        init_metrics();
        Router::new()
            .route("/metrics", get(metrics_authenticated))
            .with_state(MetricsAuthState {
                auth_token: auth_token.map(String::from),
                admin_token: admin_token.map(String::from),
                permission_source,
                auth_failure_limiter: None,
            })
    }

    async fn get_metrics(app: Router, bearer: Option<&str>) -> StatusCode {
        let mut req = Request::builder().method("GET").uri("/metrics");
        if let Some(b) = bearer {
            req = req.header("authorization", format!("Bearer {b}"));
        }
        app.oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    /// On the network listener (auth configured) an unauthenticated scrape is
    /// rejected; a valid query or admin bearer is accepted.
    #[tokio::test]
    async fn metrics_requires_auth_on_network_listener() {
        // No bearer → 401.
        assert_eq!(
            get_metrics(app(Some("query-tok"), Some("admin-tok")), None).await,
            StatusCode::UNAUTHORIZED
        );
        // Wrong bearer → 401.
        assert_eq!(
            get_metrics(app(Some("query-tok"), Some("admin-tok")), Some("nope")).await,
            StatusCode::UNAUTHORIZED
        );
        // Valid query token → 200.
        assert_eq!(
            get_metrics(app(Some("query-tok"), Some("admin-tok")), Some("query-tok")).await,
            StatusCode::OK
        );
        // Valid admin token → 200.
        assert_eq!(
            get_metrics(app(Some("query-tok"), Some("admin-tok")), Some("admin-tok")).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn enabled_policy_reserves_metrics_for_admin() {
        use nestweaver_engine::authz::StaticConfigPermissionSource;
        use std::sync::Arc;
        let grants =
            std::collections::HashMap::from([("query-tok".to_string(), vec!["repo".to_string()])]);
        for source in [
            StaticConfigPermissionSource::new(grants.clone()),
            StaticConfigPermissionSource::new(Default::default())
                .with_project_rules(grants.clone()),
        ] {
            let source = Arc::new(source);
            let app = policy_app(Some("query-tok"), Some("admin-tok"), source.clone());
            assert_eq!(
                get_metrics(app.clone(), Some("query-tok")).await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                get_metrics(app.clone(), Some("wrong")).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(get_metrics(app, Some("admin-tok")).await, StatusCode::OK);
            assert_eq!(
                get_metrics(
                    policy_app(Some("query-tok"), None, source.clone()),
                    Some("query-tok")
                )
                .await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                get_metrics(policy_app(None, None, source), None).await,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[tokio::test]
    async fn metrics_consults_the_effective_permission_source_for_each_request() {
        use nestweaver_engine::authz::{Identity, PermissionSource, VisibleRepos};
        use std::sync::atomic::{AtomicBool, Ordering};
        struct TogglePolicy(AtomicBool);
        impl PermissionSource for TogglePolicy {
            fn visible_repos(&self, _: &Identity, _: &[nestweaver_schema::Repo]) -> VisibleRepos {
                if self.is_enabled() {
                    VisibleRepos::Only(Default::default())
                } else {
                    VisibleRepos::All
                }
            }
            fn is_enabled(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
        }
        let source = std::sync::Arc::new(TogglePolicy(AtomicBool::new(false)));
        let app = policy_app(Some("query-tok"), Some("admin-tok"), source.clone());
        assert_eq!(
            get_metrics(app.clone(), Some("query-tok")).await,
            StatusCode::OK
        );
        source.0.store(true, Ordering::Release);
        let request = |token| {
            Request::builder()
                .uri("/metrics")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let denied = app.clone().oneshot(request("query-tok")).await.unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let denied_body = axum::body::to_bytes(denied.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&denied_body).contains("nestweaver_"));
        let admin = app.clone().oneshot(request("admin-tok")).await.unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
        let admin_body = axum::body::to_bytes(admin.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&admin_body).contains("nestweaver_"));
        source.0.store(false, Ordering::Release);
        assert_eq!(get_metrics(app, Some("query-tok")).await, StatusCode::OK);
    }

    /// nw-oy9s: wrong bearers count against the shared failed-authentication
    /// budget. The 31st from one peer is answered 429 with `Retry-After`; a
    /// valid admin token from the same peer still answers 200.
    #[tokio::test]
    async fn wrong_metrics_bearers_are_throttled_per_peer_and_a_valid_token_still_passes() {
        init_metrics();
        let app = Router::new()
            .route("/metrics", get(metrics_authenticated))
            .with_state(MetricsAuthState {
                auth_token: Some("query-tok".to_string()),
                admin_token: Some("admin-tok".to_string()),
                permission_source: disabled_source(),
                auth_failure_limiter: Some(std::sync::Arc::new(
                    nestweaver_schema::http_auth::AuthRateLimiter::for_auth_failures(),
                )),
            });
        let peer: std::net::SocketAddr = "192.0.2.8:40000".parse().unwrap();
        let call = |token: &str| {
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .header("authorization", format!("Bearer {token}"))
                .extension(axum::extract::ConnectInfo(peer))
                .body(Body::empty())
                .unwrap()
        };
        for _ in 0..nestweaver_schema::http_auth::AUTH_FAILURE_LIMIT_PER_MIN {
            let resp = app.clone().oneshot(call("nope")).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        let resp = app.clone().oneshot(call("nope")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().get(header::RETRY_AFTER).is_some());
        let resp = app.oneshot(call("admin-tok")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// With no auth configured (loopback-only dev bind) the endpoint stays open
    /// so local Prometheus scrapes keep working without a token.
    #[tokio::test]
    async fn metrics_open_without_auth_token() {
        assert_eq!(get_metrics(app(None, None), None).await, StatusCode::OK);
    }
}
