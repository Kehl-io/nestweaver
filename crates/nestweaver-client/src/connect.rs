//! `nestweaver connect` — validate and register an upstream server.

use anyhow::{Context, Result};
use tonic::transport::Channel;

use crate::discovery::{RoutingMode, UpstreamConfig, save_upstream};

// ── Device-flow authentication (OAuth 2.0 Device Grant, RFC 8628) ──────

/// Default seconds between token polls when the server omits `interval`.
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
/// Default grant lifetime when the server omits `expires_in`.
const DEFAULT_EXPIRES_IN_SECS: u64 = 600;

fn default_interval() -> u64 {
    DEFAULT_POLL_INTERVAL_SECS
}

fn default_expires_in() -> u64 {
    DEFAULT_EXPIRES_IN_SECS
}

/// Response from `POST /auth/device` (RFC 8628 §3.2).
#[derive(Debug, serde::Deserialize)]
struct DeviceAuthResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
}

fn bounded_device_error_body(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(512)])
        .chars()
        .filter(|ch| !ch.is_control())
        .collect()
}

/// Derive the HTTP(S) base URL for the device-flow auth endpoints from a gRPC
/// connect URL.
///
/// The MCP/admin HTTP listener runs on the gRPC port + 1, using `http` for
/// plaintext gRPC (`grpc://`, `http://`, or no scheme) and `https` for TLS
/// gRPC (`grpcs://`, `https://`). An explicit port is required so we can derive
/// the HTTP port.
fn device_http_base(url: &str) -> Result<String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("grpcs://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else if let Some(r) = url.strip_prefix("grpc://") {
        (false, r)
    } else {
        (false, url)
    };

    // We only need the authority — drop any path/query.
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let (host, grpc_port) = authority
        .rsplit_once(':')
        .context("device flow requires an explicit port in the server URL")?;
    let grpc_port: u16 = grpc_port
        .parse()
        .with_context(|| format!("invalid port in server URL: {grpc_port}"))?;
    let http_port = grpc_port
        .checked_add(1)
        .context("server port too high to derive the HTTP port")?;

    let scheme = if tls { "https" } else { "http" };
    Ok(format!("{scheme}://{host}:{http_port}"))
}

/// Control-flow decision for one iteration of the device-flow token poll.
///
/// Extracted from the poll loop so the branch logic (RFC 8628 §3.5) is unit
/// testable without driving real HTTP, sleeps, or a browser.
#[derive(Debug, PartialEq, Eq)]
enum PollOutcome {
    /// Access token granted — carries the extracted token.
    Granted(String),
    /// Approval still pending — keep polling at the current interval.
    Pending,
    /// Server asked us to slow down — back off, then keep polling.
    SlowDown,
    /// Terminal failure with a user-facing message.
    Failed(String),
}

/// Classify one `/auth/token` response into a [`PollOutcome`].
///
/// `status_success` is whether the HTTP status was 2xx; `status_code` is the raw
/// status used only to enrich the catch-all error message; `body` is the parsed
/// JSON (or `Null` if the body didn't parse). The access token is never logged.
fn classify_token_response(
    status_success: bool,
    status_code: u16,
    body: &serde_json::Value,
) -> PollOutcome {
    if status_success {
        return match body.get("access_token").and_then(|v| v.as_str()) {
            Some(token) => PollOutcome::Granted(token.to_string()),
            None => PollOutcome::Failed(
                "token endpoint returned success without an access token".to_string(),
            ),
        };
    }

    match body.get("error").and_then(|v| v.as_str()) {
        Some("authorization_pending") => PollOutcome::Pending,
        // RFC 8628 §3.5: back off by 5s and keep polling.
        Some("slow_down") => PollOutcome::SlowDown,
        Some("expired_token") => PollOutcome::Failed(
            "device code expired before approval — please run connect again".to_string(),
        ),
        Some(other) => PollOutcome::Failed(format!("device authorization failed: {other}")),
        None => PollOutcome::Failed(format!("device authorization failed (HTTP {status_code})")),
    }
}

/// Build an HTTP client, trusting an optional self-signed CA (matching the
/// `--ca-cert` used for the gRPC connection).
pub fn build_http_client(ca_cert: Option<&std::path::Path>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();
    if let Some(ca_path) = ca_cert {
        let pem = std::fs::read(ca_path)
            .with_context(|| format!("failed to read CA cert: {}", ca_path.display()))?;
        // `from_pem` only stores the bytes; an empty or key-only file would
        // fail later as an opaque `UnknownIssuer`. Parse the bundle up front
        // (nw-knuq).
        let certs = reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("invalid CA certificate PEM in {}", ca_path.display()))?;
        if certs.is_empty() {
            anyhow::bail!("CA file {} contains no PEM certificate", ca_path.display());
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().context("failed to build HTTP client")
}

/// Run the device-authorization grant against the server's `/auth` endpoints
/// and return the granted access token.
///
/// Prints the user code and opens the verification URL in a browser (gh-style),
/// then polls `/auth/token` honoring `authorization_pending`, `slow_down`, and
/// `expired_token`. The access token is never logged.
///
/// The initial `/auth/device` request is made *before* any user-facing output,
/// so callers can cleanly fall back to a token-less connect when the endpoint
/// is unavailable (e.g. a server without auth configured).
pub async fn device_flow_authenticate(
    url: &str,
    ca_cert: Option<&std::path::Path>,
) -> Result<String> {
    let base = device_http_base(url)?;
    let http = build_http_client(ca_cert)?;

    // 1. Request a device + user code.
    let resp = http
        .post(format!("{base}/auth/device"))
        .send()
        .await
        .context("failed to reach the device authorization endpoint")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let mut resp = resp;
        // Bound untrusted server text and strip control characters before
        // presenting it in a terminal.
        let detail = resp
            .chunk()
            .await
            .ok()
            .flatten()
            .map(|bytes| bounded_device_error_body(&bytes))
            .unwrap_or_default();
        if detail.is_empty() {
            anyhow::bail!("device authorization endpoint returned HTTP {status}");
        }
        anyhow::bail!("device authorization endpoint returned HTTP {status}: {detail}");
    }
    let auth: DeviceAuthResponse = resp
        .json()
        .await
        .context("invalid device authorization response")?;

    // Some servers do not host an approval page; their administrator uses
    // the authenticated approval endpoint instead.
    eprintln!();
    if auth.verification_uri.trim().is_empty() {
        eprintln!(
            "Ask an administrator to approve this code with POST {base}/auth/device/approve:"
        );
        eprintln!("  {}", auth.user_code);
    } else {
        eprintln!("To authenticate, open this URL in your browser:");
        eprintln!("  {}", auth.verification_uri);
        eprintln!("And enter the code:  {}", auth.user_code);
        let complete = auth.verification_uri_complete.trim();
        if should_auto_open(complete, &base) {
            if open::that(complete).is_ok() {
                eprintln!("(opened your browser to {complete})");
            }
        } else {
            eprintln!(
                "(not opening the browser automatically: the verification URL is not an http(s) URL on the server you connected to)"
            );
        }
    }
    eprintln!();
    eprintln!("Waiting for approval...");

    // 3. Poll the token endpoint until approved, expired, or timed out.
    let mut interval = std::time::Duration::from_secs(auth.interval.max(1));
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(auth.expires_in.max(1));
    let token_url = format!("{base}/auth/token");
    loop {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("device authorization timed out before approval — please try again");
        }
        tokio::time::sleep(interval).await;

        let resp = http
            .post(&token_url)
            .json(&serde_json::json!({ "device_code": auth.device_code }))
            .send()
            .await
            .context("failed to poll the token endpoint")?;
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);

        match classify_token_response(status.is_success(), status.as_u16(), &body) {
            PollOutcome::Granted(token) => {
                eprintln!("Authentication successful.");
                return Ok(token);
            }
            PollOutcome::Pending => continue,
            PollOutcome::SlowDown => {
                interval += std::time::Duration::from_secs(5);
            }
            PollOutcome::Failed(msg) => anyhow::bail!(msg),
        }
    }
}

/// Connect to an upstream server, validate with HealthCheck, save config.
///
/// Prints status to stderr so callers can pipe stdout if needed.
pub async fn connect_upstream(
    url: &str,
    token: Option<&str>,
    name: Option<&str>,
    mode: RoutingMode,
    ca_cert: Option<&std::path::Path>,
) -> Result<UpstreamConfig> {
    let validated = validate_upstream(url, token, ca_cert).await?;

    let config = UpstreamConfig {
        name: Some(name.unwrap_or("upstream").to_string()),
        url: validated.grpc_url,
        token: token.map(|t| t.to_string()),
        repos: vec![],
        mode,
        timeout: "1s".to_string(),
        ca_cert: ca_cert.map(|p| p.display().to_string()),
        fallback_timeout: None,
        vault_mappings: Default::default(),
    };

    let saved_path = save_upstream(&config)?;

    eprintln!("Connected to {} (v{})", url, validated.version);
    eprintln!("  {} repos indexed", validated.repo_count);
    eprintln!("  Config saved to {}", saved_path.display());

    Ok(config)
}

/// What `connect` learned from an upstream before saving it.
struct ValidatedUpstream {
    grpc_url: String,
    version: String,
    repo_count: usize,
}

/// Dial the upstream, then validate it with `HealthCheck` and `RepoStates`.
/// Nothing is saved, so a test can drive it against an in-process server.
async fn validate_upstream(
    url: &str,
    token: Option<&str>,
    ca_cert: Option<&std::path::Path>,
) -> Result<ValidatedUpstream> {
    // Normalize URL — tonic needs an http(s) scheme.
    let grpc_url = if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else if url.starts_with("grpcs://") {
        url.replacen("grpcs://", "https://", 1)
    } else if url.starts_with("grpc://") {
        url.replacen("grpc://", "http://", 1)
    } else {
        format!("http://{}", url)
    };

    // Connect and validate via HealthCheck.
    let mut endpoint = Channel::from_shared(grpc_url.clone()).context("invalid upstream URL")?;

    // nw-833: https:// gets system roots by default; --ca-cert adds to them.
    endpoint =
        nestweaver_federation::upstream::configure_endpoint_tls(endpoint, &grpc_url, ca_cert)?;

    let channel = endpoint.connect().await.with_context(|| {
        if grpc_url.starts_with("https://") {
            "failed to connect to upstream server (TLS: system roots are trusted by default; \
             for a private CA pass --ca-cert <pem>)"
        } else {
            "failed to connect to upstream server (plain-text http/grpc; use grpcs:// for TLS)"
        }
    })?;

    let mut client =
        nestweaver_proto::nest_weaver_daemon_client::NestWeaverDaemonClient::new(channel)
            .max_decoding_message_size(256 * 1024 * 1024)
            .max_encoding_message_size(256 * 1024 * 1024);

    // Build HealthCheck request with optional auth.
    let mut req = tonic::Request::new(nestweaver_proto::HealthCheckRequest {});
    if let Some(t) = token {
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", t)
                .parse()
                .context("invalid token format")?,
        );
    }

    let resp = client
        .health_check(req)
        .await
        .context("server health check failed — check URL and token")?
        .into_inner();

    // Query RepoStates to show available repos.
    let mut req = tonic::Request::new(nestweaver_proto::RepoStatesRequest {});
    if let Some(t) = token
        && let Ok(val) = format!("Bearer {}", t).parse()
    {
        req.metadata_mut().insert("authorization", val);
    }
    let repo_count = client
        .repo_states(req)
        .await
        .context("upstream is reachable but repository inventory is unavailable; connection was not saved; check authorization and retry")?
        .into_inner().repos.len();

    Ok(ValidatedUpstream {
        grpc_url,
        version: resp.version,
        repo_count,
    })
}

/// Whether the device-flow verification URI may be handed to the OS opener:
/// an `http`/`https` URL with a non-empty host that is the same host as the
/// server base URL we connected to.
fn should_auto_open(verification_uri: &str, connected_base: &str) -> bool {
    let (Ok(uri), Ok(base)) = (
        reqwest::Url::parse(verification_uri.trim()),
        reqwest::Url::parse(connected_base),
    ) else {
        return false;
    };
    matches!(uri.scheme(), "http" | "https")
        && uri.host_str().is_some_and(|h| {
            !h.is_empty() && base.host_str().is_some_and(|b| b.eq_ignore_ascii_case(h))
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn device_error_body_is_bounded_and_terminal_safe() {
        let body = b"device authorization capacity reached; retry later\x1b[31m";
        let text = super::bounded_device_error_body(body);
        assert!(text.contains("capacity reached; retry later"));
        assert!(!text.contains('\x1b'));
        assert!(super::bounded_device_error_body(&vec![b'x'; 600]).len() <= 512);
    }

    use super::*;

    /// nw-knuq: a CA file with no certificate is refused when the client is
    /// built, not later as an opaque `UnknownIssuer`.
    #[test]
    fn a_ca_file_without_a_certificate_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, b"").unwrap();
        let key_only = dir.path().join("key.pem");
        std::fs::write(
            &key_only,
            b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        for path in [&empty, &key_only] {
            let error = build_http_client(Some(path)).unwrap_err();
            assert!(
                format!("{error:#}").contains("contains no PEM certificate"),
                "{error:#}"
            );
        }
        assert!(build_http_client(None).is_ok());
    }

    /// A fake upstream for `connect`: `HealthCheck` answers as the server
    /// answers a restricted token (empty `db_path`, `db_path_fingerprint` and
    /// `instance_id`), and both RPCs refuse a request without the bearer token.
    #[derive(Clone)]
    struct RestrictedUpstream;

    impl tonic::server::NamedService for RestrictedUpstream {
        const NAME: &'static str = "nestweaver.daemon.v1.NestWeaverDaemon";
    }

    fn bearer_ok<T>(request: &tonic::Request<T>) -> bool {
        request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some("Bearer restricted-token")
    }

    impl tower::Service<tonic::codegen::http::Request<tonic::body::Body>> for RestrictedUpstream {
        type Response = tonic::codegen::http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
        >;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(
            &mut self,
            request: tonic::codegen::http::Request<tonic::body::Body>,
        ) -> Self::Future {
            Box::pin(async move {
                #[derive(Clone)]
                struct Health;
                impl tonic::server::UnaryService<nestweaver_proto::HealthCheckRequest> for Health {
                    type Response = nestweaver_proto::HealthCheckResponse;
                    type Future =
                        std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
                    fn call(
                        &mut self,
                        request: tonic::Request<nestweaver_proto::HealthCheckRequest>,
                    ) -> Self::Future {
                        if !bearer_ok(&request) {
                            return std::future::ready(Err(tonic::Status::unauthenticated(
                                "missing bearer token",
                            )));
                        }
                        std::future::ready(Ok(tonic::Response::new(
                            nestweaver_proto::HealthCheckResponse {
                                version: "9.9.9".to_string(),
                                db_path: String::new(),
                                db_path_fingerprint: String::new(),
                                instance_id: String::new(),
                                ..Default::default()
                            },
                        )))
                    }
                }
                #[derive(Clone)]
                struct RepoStates;
                impl tonic::server::UnaryService<nestweaver_proto::RepoStatesRequest> for RepoStates {
                    type Response = nestweaver_proto::RepoStatesResponse;
                    type Future =
                        std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;
                    fn call(
                        &mut self,
                        request: tonic::Request<nestweaver_proto::RepoStatesRequest>,
                    ) -> Self::Future {
                        if !bearer_ok(&request) {
                            return std::future::ready(Err(tonic::Status::unauthenticated(
                                "missing bearer token",
                            )));
                        }
                        std::future::ready(Ok(tonic::Response::new(
                            nestweaver_proto::RepoStatesResponse {
                                repos: vec![nestweaver_proto::RepoState::default()],
                            },
                        )))
                    }
                }
                let path = request.uri().path().to_owned();
                Ok(if path.ends_with("/HealthCheck") {
                    tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(Health, request)
                        .await
                } else if path.ends_with("/RepoStates") {
                    tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(RepoStates, request)
                        .await
                } else {
                    tonic::Status::unimplemented(format!("fake upstream: {path}")).into_http()
                })
            })
        }
    }

    /// nw-h6k5 acceptance 3: `connect` with a restricted bearer token still
    /// succeeds when `HealthCheck` withholds the database path, its
    /// fingerprint and the instance id. The validation half is driven, so the
    /// test saves no upstream into the user's config directory.
    #[tokio::test]
    async fn connect_succeeds_against_a_restricted_health_check() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(RestrictedUpstream)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await;
        });

        let url = format!("http://{addr}");
        let validated = validate_upstream(&url, Some("restricted-token"), None)
            .await
            .expect("connect must accept a restricted health check");
        assert_eq!(validated.grpc_url, url);
        assert_eq!(validated.version, "9.9.9");
        assert_eq!(validated.repo_count, 1);

        // Counterweight: the fake really checks the token.
        assert!(validate_upstream(&url, None, None).await.is_err());
        task.abort();
    }

    #[test]
    fn auto_open_requires_http_and_the_connected_host() {
        // nw-884
        let base = "https://nw.example:9379";
        assert!(should_auto_open(
            "https://nw.example:9379/admin/device-approve?user_code=AB",
            base
        ));
        assert!(should_auto_open("  http://NW.example/x  ", base));
        // Host mismatch: a hostile server pointing the browser elsewhere.
        assert!(!should_auto_open(
            "https://evil.test/admin/device-approve",
            base
        ));
        // Non-http(s) schemes and degenerate URLs.
        assert!(!should_auto_open("javascript://nw.example/x", base));
        assert!(!should_auto_open("file:///etc/passwd", base));
        assert!(!should_auto_open("http://", base));
        assert!(!should_auto_open("http:///x", base));
        assert!(!should_auto_open("", base));
        assert!(!should_auto_open("https://nw.example/x", "not a url"));
    }

    #[test]
    fn device_http_base_derives_http_port_and_scheme() {
        // Plaintext schemes → http on grpc_port + 1.
        assert_eq!(
            device_http_base("grpc://host:9378").unwrap(),
            "http://host:9379"
        );
        assert_eq!(
            device_http_base("http://host:9378").unwrap(),
            "http://host:9379"
        );
        // No scheme defaults to plaintext.
        assert_eq!(
            device_http_base("nestweaver.acme.com:9378").unwrap(),
            "http://nestweaver.acme.com:9379"
        );
        // TLS schemes → https.
        assert_eq!(
            device_http_base("grpcs://host:9378").unwrap(),
            "https://host:9379"
        );
        assert_eq!(
            device_http_base("https://host:9378").unwrap(),
            "https://host:9379"
        );
    }

    #[test]
    fn device_http_base_ignores_trailing_path() {
        assert_eq!(
            device_http_base("grpcs://host:9378/some/path").unwrap(),
            "https://host:9379"
        );
    }

    #[test]
    fn device_http_base_requires_explicit_port() {
        assert!(device_http_base("grpc://host").is_err());
        assert!(device_http_base("host").is_err());
    }

    #[test]
    fn device_http_base_rejects_non_numeric_port() {
        assert!(device_http_base("grpc://host:abc").is_err());
    }

    #[test]
    fn classify_token_response_extracts_access_token_on_success() {
        let body = serde_json::json!({ "access_token": "org-query-token" });
        assert_eq!(
            classify_token_response(true, 200, &body),
            PollOutcome::Granted("org-query-token".to_string())
        );
    }

    #[test]
    fn classify_token_response_success_without_token_is_failure() {
        let body = serde_json::json!({ "something_else": true });
        match classify_token_response(true, 200, &body) {
            PollOutcome::Failed(msg) => assert!(msg.contains("without an access token")),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn classify_token_response_maps_pending_and_slow_down() {
        let pending = serde_json::json!({ "error": "authorization_pending" });
        assert_eq!(
            classify_token_response(false, 400, &pending),
            PollOutcome::Pending
        );

        let slow = serde_json::json!({ "error": "slow_down" });
        assert_eq!(
            classify_token_response(false, 400, &slow),
            PollOutcome::SlowDown
        );
    }

    #[test]
    fn classify_token_response_maps_expired_and_other_errors() {
        let expired = serde_json::json!({ "error": "expired_token" });
        match classify_token_response(false, 400, &expired) {
            PollOutcome::Failed(msg) => assert!(msg.contains("expired")),
            other => panic!("expected Failed, got {other:?}"),
        }

        let other = serde_json::json!({ "error": "access_denied" });
        match classify_token_response(false, 403, &other) {
            PollOutcome::Failed(msg) => assert!(msg.contains("access_denied")),
            outcome => panic!("expected Failed, got {outcome:?}"),
        }
    }

    #[test]
    fn classify_token_response_unparseable_body_includes_status() {
        // No `error` field (e.g. body failed to parse → Null) surfaces the HTTP
        // status in the message so the failure is diagnosable.
        match classify_token_response(false, 503, &serde_json::Value::Null) {
            PollOutcome::Failed(msg) => assert!(msg.contains("503")),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn device_auth_response_parses_and_defaults() {
        // Server-provided values are used as-is.
        let full: DeviceAuthResponse = serde_json::from_str(
            r#"{
                "device_code": "dc",
                "user_code": "ABCD1234",
                "verification_uri": "http://host:9379/admin",
                "verification_uri_complete": "http://host:9379/admin?user_code=ABCD1234",
                "expires_in": 300,
                "interval": 10
            }"#,
        )
        .unwrap();
        assert_eq!(full.device_code, "dc");
        assert_eq!(full.user_code, "ABCD1234");
        assert_eq!(full.expires_in, 300);
        assert_eq!(full.interval, 10);

        // Missing expires_in / interval fall back to sane defaults.
        let partial: DeviceAuthResponse = serde_json::from_str(
            r#"{
                "device_code": "dc",
                "user_code": "ABCD1234",
                "verification_uri": "http://host:9379/admin",
                "verification_uri_complete": "http://host:9379/admin?user_code=ABCD1234"
            }"#,
        )
        .unwrap();
        assert_eq!(partial.expires_in, DEFAULT_EXPIRES_IN_SECS);
        assert_eq!(partial.interval, DEFAULT_POLL_INTERVAL_SECS);
    }
}
