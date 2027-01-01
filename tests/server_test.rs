//! Integration tests for NestWeaver server mode.
//!
//! Run with:
//!   cargo test --test server_test -- --test-threads=1

#[path = "helpers/catalogue_contract.rs"]
mod catalogue_contract;
mod helpers;

use std::process::Command as StdCommand;

use hmac::{Hmac, KeyInit, Mac};
use nestweaver_client::DaemonClient;
use nestweaver_client::discovery::{RoutingMode, UpstreamConfig};
use nestweaver_client::hybrid::{
    HybridClient, TraceBoundary, detect_boundaries_in_trace, flow_trace_with_stitching,
};
use nestweaver_client::upstream::UpstreamHandle;
use nestweaver_proto::nest_weaver_daemon_client::NestWeaverDaemonClient;
use nestweaver_proto::{
    BackupRequest, BrainSearchRequest, BrainStatusRequest, EmbedRequest, EmbedResponse,
    JsonRequest, RepoStatesRequest,
};
use serde_json::{Value, json};
use sha2::Sha256;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Certificate, ClientTlsConfig};

/// Create a minimal git repo with a JS file for indexing.
fn write_test_repo(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(dir)
        .output()
        .unwrap();
    std::fs::write(dir.join("main.js"), "function greet(name) { return name; }").unwrap();
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args([
            "-c",
            "user.email=test@test.com",
            "-c",
            "user.name=Test",
            "commit",
            "-m",
            "init",
        ])
        .current_dir(dir)
        .output()
        .unwrap();
}

/// Create a git repo populated with the given `(relative_path, contents)`
/// files. Parent directories are created on demand so callers can place files
/// under subdirectories (e.g. `"server/main.js"`).
fn write_repo_files(dir: &std::path::Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(dir)
        .output()
        .unwrap();
    for (rel, contents) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, contents).unwrap();
    }
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args([
            "-c",
            "user.email=test@test.com",
            "-c",
            "user.name=Test",
            "commit",
            "-m",
            "init",
        ])
        .current_dir(dir)
        .output()
        .unwrap();
}

/// Index `repo_dir` into `db_path` using the no-daemon path (so the on-disk DB
/// exists before a `ServerGuard` serves it). Panics with the indexer's stderr
/// on failure. Returns the child's combined stdout+stderr so tests can embed
/// it in forensic failure messages (nw-043); most callers may ignore it.
fn index_repo(repo_dir: &std::path::Path, db_path: &std::path::Path) -> String {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    format!(
        "--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// A bearer token that satisfies the daemon's 32-byte minimum for
/// `--auth-token`. Used for every server started in the hybrid tests.
const HYBRID_TOKEN: &str = "hybrid-integration-secret-token-0123456789abcdef";

/// Connect a local `DaemonClient` to an already-running daemon (started via
/// `ServerGuard`) over its Unix domain socket. The socket is bound before the
/// port file is written, so by the time `ServerGuard::start` returns it should
/// exist — but retry briefly to absorb any accept-loop start-up jitter. The
/// budget (10 s) is sized for full-workspace parallel test load, where the
/// daemon's accept loop can be starved well past the old 10×150 ms window.
async fn connect_local(db_path: &std::path::Path) -> DaemonClient {
    let mut last_err = None;
    for _ in 0..40 {
        match DaemonClient::connect_existing(db_path).await {
            Ok(client) => return client,
            Err(e) => {
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
    panic!(
        "failed to connect to local daemon over UDS: {}",
        last_err.expect("at least one attempt")
    );
}

/// Build an `UpstreamHandle` in `Merge` mode pointing at a `ServerGuard`'s gRPC
/// address with the given bearer token. Empty `repos` globs => matches every
/// query, so the merge path always selects it. The upstream timeout is
/// load-tolerant: 5 s was too tight when the full workspace test suite runs in
/// parallel and the upstream server competes for CPU.
fn merge_upstream(grpc_addr: String, token: &str) -> UpstreamHandle {
    let cfg = UpstreamConfig {
        name: Some("server".to_string()),
        url: grpc_addr,
        token: Some(token.to_string()),
        mode: RoutingMode::Merge,
        repos: vec![],
        timeout: "15s".to_string(),
        fallback_timeout: None,
        vault_mappings: Default::default(),
        ca_cert: None,
    };
    UpstreamHandle::from_config(&cfg).expect("build upstream handle")
}

/// Collect `_meta.sources` from a hybrid response as owned strings.
fn meta_sources(resp: &Value) -> Vec<String> {
    resp["_meta"]["sources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn server_starts_and_writes_port_file() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index first (no daemon) so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let port = guard.grpc_port();
    assert!(port > 0, "bound port should be nonzero");
}

#[tokio::test]
async fn server_tcp_brain_status() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index first (no daemon) so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);

    // Connect tonic gRPC client to TCP port
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");

    let mut client = NestWeaverDaemonClient::new(channel);

    let response = client
        .brain_status(BrainStatusRequest {})
        .await
        .expect("BrainStatus RPC failed over TCP");

    let status = response.into_inner();
    // We indexed one repo, so repo_count should be >= 1
    assert!(
        status.repo_count >= 1,
        "expected at least 1 repo, got {}",
        status.repo_count
    );
}

#[tokio::test]
async fn server_exposes_read_only_embed_plan_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.expect("gRPC channel must be ready");
    let response: Result<tonic::Response<EmbedResponse>, tonic::Status> = grpc
        .unary(
            tonic::Request::new(EmbedRequest {
                scope: "all".to_string(),
                force: false,
                batch_size: 0,
                repair_identity: false,
            }),
            PathAndQuery::from_static("/nestweaver.daemon.v1.NestWeaverDaemon/PlanEmbed"),
            tonic_prost::ProstCodec::default(),
        )
        .await;

    assert!(
        response.is_ok(),
        "PlanEmbed must be available before committing to a long embed run: {response:?}"
    );
}

#[test]
fn cli_embed_empty_scope_does_not_load_the_embedding_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // This repository has symbols but no notes. A truly empty scope has
    // nothing to recover, even when the embedding runtime is unavailable.
    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "empty-embed-scope"
[snapshot_storage]
backend = "local"
path = {snapshots:?}
[workspace]
backend = "local"
path = {workspace:?}
[inference]
endpoint = "http://127.0.0.1:1"
embedding_model = "unused"
summary_model = "unused"
[git]
credential_method = "ssh"
[embedding]
cache_dir = {cache:?}
"#,
            snapshots = dir.path().join("snapshots").display().to_string(),
            workspace = dir.path().join("workspace").display().to_string(),
            cache = dir.path().join("model-cache").display().to_string()
        ),
    )
    .unwrap();
    let _guard = helpers::server_guard::ServerGuard::start_with_config(&db_path, &config_path);
    // Both commands use the configured daemon owned by this guard. Indexing
    // before startup through the legacy helper could autostart a second owner
    // when the binary is compiled without the CI-only direct-mode feature.
    let index = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        index.status.success(),
        "configured daemon index failed: {}",
        String::from_utf8_lossy(&index.stderr)
    );
    // The preflight is a daemon RPC, so this must exercise the daemon route.
    // CI exports NESTWEAVER_NO_DAEMON=1 for the whole test job, which
    // `resolve_use_daemon` honors under GitHub Actions runner context — the
    // CLI would then take the direct path and collide with the write lock the
    // guard's daemon holds.
    // Clear the bypass for this child so the route is the same everywhere
    // (same idiom as `daemon_cmd` in tests/parity_test.rs).
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args([
            "embed",
            "--scope",
            "notes",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "embed no-op failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Embedding plan: 0 eligible,"),
        "missing preflight counts: {stderr}"
    );
    assert!(
        stderr.contains("No embedding work required; every scoped node already has an authoritative sidecar embedding."),
        "missing no-op outcome: {stderr}"
    );
    assert!(
        !stderr.contains("Embedding via daemon"),
        "a no-op plan must not load the embedding runtime: {stderr}"
    );
}

#[tokio::test]
async fn server_transport_parity() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index (no daemon) so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);

    // ── TCP query via tonic ──────────────────────────────────────────
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");
    let mut tcp_client = NestWeaverDaemonClient::new(channel);
    let tcp_status = tcp_client
        .brain_status(BrainStatusRequest {})
        .await
        .expect("BrainStatus RPC failed over TCP")
        .into_inner();

    // ── UDS query via CLI (daemon is running, CLI routes through UDS) ─
    // Clear the bypass: CI exports NESTWEAVER_NO_DAEMON=1 job-wide, which would
    // send this down the direct path and quietly stop exercising UDS routing —
    // the assertion would still pass, testing the wrong thing.
    let cli_output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .args([
            "brain",
            "status",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        cli_output.status.success(),
        "CLI status --json failed: {}",
        String::from_utf8_lossy(&cli_output.stderr)
    );

    // Parse CLI JSON output. The pretty-printed JSON may span multiple lines,
    // so we find the first '{' and parse from there.
    let stdout = String::from_utf8_lossy(&cli_output.stdout);
    let json_start = stdout.find('{').expect("no JSON object in CLI output");
    let cli_json: serde_json::Value =
        serde_json::from_str(&stdout[json_start..]).expect("CLI output is not valid JSON");

    // ── Assert parity ────────────────────────────────────────────────
    let cli_repo_count = cli_json["repo_count"]
        .as_i64()
        .expect("CLI JSON missing repo_count");
    assert_eq!(
        tcp_status.repo_count as i64, cli_repo_count,
        "repo_count mismatch between TCP ({}) and UDS ({})",
        tcp_status.repo_count, cli_repo_count
    );

    let cli_vault_count = cli_json["vault_count"]
        .as_i64()
        .expect("CLI JSON missing vault_count");
    assert_eq!(
        tcp_status.vault_count as i64, cli_vault_count,
        "vault_count mismatch between TCP ({}) and UDS ({})",
        tcp_status.vault_count, cli_vault_count
    );

    let cli_notes = cli_json["notes"].as_i64().expect("CLI JSON missing notes");
    assert_eq!(
        tcp_status.notes as i64, cli_notes,
        "notes mismatch between TCP ({}) and UDS ({})",
        tcp_status.notes, cli_notes
    );
}

#[tokio::test]
async fn server_auth_rejects_unauthenticated() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start_with_auth(&db_path, HYBRID_TOKEN);

    // An authenticated server still starts without policy, with diagnostics
    // in both destinations. The token remains an authentication input only.
    let notice = "Authenticated server has no enabled [authz] rules";
    let instance_id = nestweaver_daemon::lifecycle::instance_id_from_db_path(&db_path);
    let logs = nestweaver_daemon::lifecycle::log_dir(&instance_id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let stderr = guard.stderr_tail();
        let log = std::fs::read_dir(&logs)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("daemon.log")
            })
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .collect::<String>();
        if stderr.contains(notice) && log.contains(notice) {
            assert_eq!(stderr.matches(notice).count(), 1);
            assert_eq!(log.matches(notice).count(), 1);
            assert!(!stderr.contains(HYBRID_TOKEN));
            assert!(!log.contains(HYBRID_TOKEN));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected unrestricted authorization notice on stderr and in the daemon log"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // Connect without a bearer token — should be rejected.
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");

    let mut client = NestWeaverDaemonClient::new(channel);

    let result = client.brain_status(BrainStatusRequest {}).await;
    assert!(result.is_err(), "expected UNAUTHENTICATED error");
    let status = result.unwrap_err();
    assert_eq!(
        status.code(),
        tonic::Code::Unauthenticated,
        "expected UNAUTHENTICATED, got {:?}",
        status.code()
    );
}

#[tokio::test]
async fn server_auth_passes_valid_token() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start_with_auth(
        &db_path,
        "test-secret-token-0123456789abcdef",
    );

    // Connect WITH a valid bearer token — should succeed.
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");

    let mut client =
        NestWeaverDaemonClient::with_interceptor(channel, |mut req: tonic::Request<()>| {
            req.metadata_mut().insert(
                "authorization",
                "Bearer test-secret-token-0123456789abcdef".parse().unwrap(),
            );
            Ok(req)
        });

    let response = client
        .brain_status(BrainStatusRequest {})
        .await
        .expect("BrainStatus RPC should succeed with valid token");

    let status = response.into_inner();
    assert!(
        status.repo_count >= 1,
        "expected at least 1 repo, got {}",
        status.repo_count
    );
}

/// Test cert bundle: CA cert (for client trust), server cert + key (for server identity).
struct TestCerts {
    ca_cert: std::path::PathBuf,
    server_cert: std::path::PathBuf,
    server_key: std::path::PathBuf,
}

/// Generate a CA certificate and a server certificate signed by it.
/// Returns (ca_cert, server_cert, server_key) paths.
fn generate_test_certs(dir: &std::path::Path) -> TestCerts {
    let ca_key = dir.join("ca-key.pem");
    let ca_cert = dir.join("ca-cert.pem");
    let server_key = dir.join("server-key.pem");
    let server_csr = dir.join("server.csr");
    let server_cert = dir.join("server-cert.pem");

    // 1. Generate CA key + self-signed CA cert
    let output = StdCommand::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            &ca_key.display().to_string(),
            "-out",
            &ca_cert.display().to_string(),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=Test CA",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .expect("openssl must be installed for TLS tests");
    assert!(output.status.success(), "CA cert generation failed");

    // 2. Generate server key + CSR
    let output = StdCommand::new("openssl")
        .args([
            "req",
            "-newkey",
            "rsa:2048",
            "-keyout",
            &server_key.display().to_string(),
            "-out",
            &server_csr.display().to_string(),
            "-nodes",
            "-subj",
            "/CN=localhost",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .expect("openssl CSR generation failed");
    assert!(output.status.success(), "server CSR generation failed");

    // 3. Sign server cert with CA
    let ext_file = dir.join("ext.cnf");
    std::fs::write(&ext_file, "subjectAltName=DNS:localhost,IP:127.0.0.1\n").unwrap();

    let output = StdCommand::new("openssl")
        .args([
            "x509",
            "-req",
            "-in",
            &server_csr.display().to_string(),
            "-CA",
            &ca_cert.display().to_string(),
            "-CAkey",
            &ca_key.display().to_string(),
            "-CAcreateserial",
            "-out",
            &server_cert.display().to_string(),
            "-days",
            "1",
            "-extfile",
            &ext_file.display().to_string(),
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .expect("openssl cert signing failed");
    assert!(output.status.success(), "server cert signing failed");

    TestCerts {
        ca_cert,
        server_cert,
        server_key,
    }
}

#[tokio::test]
async fn server_tls_connection() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index first so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let certs = generate_test_certs(dir.path());

    let guard = helpers::server_guard::ServerGuard::start_with_tls(
        &db_path,
        &certs.server_cert,
        &certs.server_key,
    );
    let port = guard.grpc_port();

    // Client trusts the CA that signed the server cert.
    let ca_pem = std::fs::read(&certs.ca_cert).expect("read CA cert");
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(ca_pem))
        .domain_name("localhost");

    let channel = tonic::transport::Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TLS gRPC server");

    let mut client = NestWeaverDaemonClient::new(channel);

    let response = client
        .brain_status(BrainStatusRequest {})
        .await
        .expect("BrainStatus RPC should succeed over TLS");

    let status = response.into_inner();
    assert!(
        status.repo_count >= 1,
        "expected at least 1 repo, got {}",
        status.repo_count
    );
}

#[tokio::test]
async fn server_tls_rejects_plain_tcp() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let certs = generate_test_certs(dir.path());

    let guard = helpers::server_guard::ServerGuard::start_with_tls(
        &db_path,
        &certs.server_cert,
        &certs.server_key,
    );

    // Try to connect without TLS — should fail.
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await;

    match channel {
        Err(_) => {
            // Connection refused or failed — expected when TLS is required.
        }
        Ok(ch) => {
            // Connection might succeed at TCP level but the RPC should fail.
            let mut client = NestWeaverDaemonClient::new(ch);
            let result = client.brain_status(BrainStatusRequest {}).await;
            assert!(
                result.is_err(),
                "plain TCP RPC should fail when server requires TLS"
            );
        }
    }
}

#[tokio::test]
async fn server_repo_states_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index first (no daemon) so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);

    // Connect tonic gRPC client to TCP port
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");

    let mut client = NestWeaverDaemonClient::new(channel);

    let response = client
        .repo_states(RepoStatesRequest {})
        .await
        .expect("RepoStates RPC failed");

    let repo_states = response.into_inner();
    assert!(
        !repo_states.repos.is_empty(),
        "expected at least 1 repo in RepoStates response"
    );

    let repo = &repo_states.repos[0];
    assert!(
        !repo.indexed_sha.is_empty(),
        "expected non-empty indexed_sha"
    );
    assert!(!repo.repo_uid.is_empty(), "expected non-empty repo_uid");
    assert!(!repo.repo_name.is_empty(), "expected non-empty repo_name");
}

#[tokio::test]
async fn server_mcp_http_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "server-test", "version": "1" },
            },
        }))
        .send()
        .await
        .expect("MCP HTTP request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], 1);
    assert_eq!(body["jsonrpc"], "2.0");
    assert!(body["result"]["protocolVersion"].is_string());
    assert_eq!(body["result"]["serverInfo"]["name"], "nestweaver-brain");
}

#[tokio::test]
async fn server_mcp_http_tools_list() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    // Catalogue discovery is graph-independent. Initialize a private fixture
    // without an indexing subprocess that could autostart a competing daemon.
    drop(nestweaver_store::GraphStore::open(&db_path).unwrap());

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        .send()
        .await
        .expect("MCP HTTP request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], 2);
    assert_eq!(body["jsonrpc"], "2.0");
    assert!(body.get("error").is_none(), "{body}");
    let full = nestweaver_mcp::tools::tool_list(false, false);
    let expected = full["tools"].as_array().unwrap();
    assert_eq!(expected.len(), 43, "complete default HTTP profile");
    catalogue_contract::assert_complete_catalogue_page(&body["result"], expected);
}

#[tokio::test]
async fn server_mcp_http_brain_status_tool() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "brain_status",
                "arguments": {}
            }
        }))
        .send()
        .await
        .expect("MCP HTTP tools/call request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], 10);
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["result"]["isError"], false);

    // brain_status returns repo_count in structuredContent
    let structured = &body["result"]["structuredContent"];
    assert!(
        structured["repo_count"].is_number(),
        "expected repo_count in structuredContent, got: {structured}"
    );
    assert!(
        structured["repo_count"].as_i64().unwrap() >= 1,
        "expected at least 1 repo, got {}",
        structured["repo_count"]
    );
}

#[tokio::test]
async fn server_mcp_sessions_tracked() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();
    let client = reqwest::Client::new();

    // 1. Initialize — should get Mcp-Session-Id header back.
    let resp1 = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "server-test", "version": "1" },
            },
        }))
        .send()
        .await
        .expect("first initialize failed");

    assert_eq!(resp1.status(), 200);
    let session_id_1 = resp1
        .headers()
        .get("mcp-session-id")
        .expect("initialize response should contain Mcp-Session-Id header")
        .to_str()
        .unwrap()
        .to_string();
    assert!(!session_id_1.is_empty(), "session ID should not be empty");

    // 2. Second initialize — should get a *different* session ID.
    let resp2 = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "server-test", "version": "1" },
            },
        }))
        .send()
        .await
        .expect("second initialize failed");

    assert_eq!(resp2.status(), 200);
    let session_id_2 = resp2
        .headers()
        .get("mcp-session-id")
        .expect("second initialize should also return Mcp-Session-Id")
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(
        session_id_1, session_id_2,
        "two initialize calls should produce different session IDs"
    );

    // 3. tools/call WITH session header — should succeed.
    let resp3 = client
        .post(format!("{mcp_addr}/mcp"))
        .header("mcp-session-id", &session_id_1)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
        }))
        .send()
        .await
        .expect("tools/list with session failed");

    assert_eq!(resp3.status(), 200);
    let body3: serde_json::Value = resp3.json().await.unwrap();
    assert!(
        body3["result"]["tools"].is_array(),
        "tools/list should return tools array"
    );

    // 4. tools/list WITHOUT session header — should also work (stateless fallback).
    let resp4 = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
        }))
        .send()
        .await
        .expect("stateless tools/list failed");

    assert_eq!(resp4.status(), 200);
    let body4: serde_json::Value = resp4.json().await.unwrap();
    assert!(
        body4["result"]["tools"].is_array(),
        "stateless tools/list should return tools array"
    );
}

/// Regression guard: the MCP-over-HTTP transport must thread `server_mode`
/// into tool dispatch. Before the fix, `brain_status` over HTTP reported
/// `server_mode: false` even when running `--server`, and the same missing
/// thread-local made `read_symbols` read from an empty filesystem.
#[tokio::test]
async fn server_mcp_http_reports_server_mode_true() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": { "name": "brain_status", "arguments": {} }
        }))
        .send()
        .await
        .expect("MCP HTTP tools/call request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let structured = &body["result"]["structuredContent"];
    assert_eq!(
        structured["server_mode"],
        json!(true),
        "brain_status over MCP-HTTP must report server_mode=true when running --server, got: {structured}"
    );
}

/// Regression guard: in server mode, `read_symbols` over MCP-HTTP must take the
/// server (bare-clone) code path rather than silently reading the filesystem.
/// This harness indexes from a working tree with no bare-clone workspace, so
/// the server branch is exercised and surfaces the bare-clone diagnostic note —
/// which only appears when `is_server_mode()` is true on the HTTP dispatch
/// thread. The companion `bare_index_test` proves GitBareReader returns bodies.
#[tokio::test]
async fn server_mcp_http_read_symbols_takes_server_path() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "read_symbols",
                "arguments": { "targets": ["greet"] }
            }
        }))
        .send()
        .await
        .expect("MCP HTTP read_symbols request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["result"]["isError"],
        json!(false),
        "read_symbols over HTTP should not error: {}",
        body
    );
    let structured = &body["result"]["structuredContent"];
    let note = structured["server_note"].as_str().unwrap_or("");
    assert!(
        note.contains("server mode"),
        "read_symbols in server mode must take the server code path (server_note expected); got: {structured}"
    );
}

/// Regression guard: the authenticated MCP-HTTP boundary must refuse blast
/// traversal for a query-scoped caller before seed resolution. Authorization-
/// induced subgraphs are not valid substitutes for the canonical impact graph.
#[tokio::test]
async fn server_mcp_http_blast_radius_fails_closed_for_restricted_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("authz").join("test.lbug");
    let visible_repo = dir.path().join("visible_repo");
    let hidden_repo = dir.path().join("hidden_repo");

    write_repo_files(
        &visible_repo,
        &[
            (
                "src/visible_target.js",
                "export function visibleimpacttarget() { return 1; }",
            ),
            (
                "src/visible_callers.js",
                r#"
import { visibleimpacttarget } from "./visible_target.js";
export function visiblecaller_one() { return visibleimpacttarget(); }
export function visiblecaller_two() { return visibleimpacttarget(); }
"#,
            ),
        ],
    );
    write_repo_files(
        &hidden_repo,
        &[
            (
                "src/hidden_target.js",
                "export function hiddenimpacttarget() { return 1; }",
            ),
            (
                "src/hidden_callers.js",
                r#"
import { hiddenimpacttarget } from "./hidden_target.js";
export function hiddencaller_one() { return hiddenimpacttarget(); }
export function hiddencaller_two() { return hiddenimpacttarget(); }
export function hiddencaller_three() { return hiddenimpacttarget(); }
"#,
            ),
        ],
    );
    index_repo(&visible_repo, &db_path);
    index_repo(&hidden_repo, &db_path);

    let query_token = "authz-query-token-0123456789abcdef012345";
    let admin_token = "authz-admin-token-0123456789abcdef012345";
    let snapshots_dir = dir.path().join("snapshots");
    let workspace_dir = dir.path().join("workspace");
    let snapshots_dir = snapshots_dir.display().to_string();
    let workspace_dir = workspace_dir.display().to_string();
    let config_path = dir.path().join("instance.toml");
    let config = format!(
        r#"
instance_id = "authz-process-test"
repos = []

[snapshot_storage]
backend = "local"
path = "{snapshots_dir}"

[workspace]
backend = "local"
path = "{workspace_dir}"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "text-embedding-3-small"
summary_model = "gpt-4o-mini"

[git]
credential_method = "ssh"

[authz.rules]
"{query_token}" = ["*visible_repo*"]
"#,
    );
    std::fs::write(&config_path, config).unwrap();

    let guard = helpers::server_guard::ServerGuard::start_with_admin_auth_and_config(
        &db_path,
        query_token,
        admin_token,
        &config_path,
    );
    let mcp_addr = guard.mcp_addr();
    let client = reqwest::Client::new();
    let arguments = json!({
        "changed_files": ["src/visible_target.js", "src/hidden_target.js"],
        "limit": 50
    });

    let admin_response = client
        .post(format!("{mcp_addr}/mcp"))
        .bearer_auth(admin_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 51,
            "method": "tools/call",
            "params": {
                "name": "blast_radius",
                "arguments": arguments.clone()
            }
        }))
        .send()
        .await
        .expect("admin MCP HTTP blast_radius request failed");
    assert_eq!(admin_response.status(), 200);
    let admin_body: Value = admin_response.json().await.unwrap();
    assert_eq!(
        admin_body["result"]["isError"],
        json!(false),
        "admin blast_radius failed: {admin_body}"
    );
    let admin = &admin_body["result"]["structuredContent"];

    let query_response = client
        .post(format!("{mcp_addr}/mcp"))
        .bearer_auth(query_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 52,
            "method": "tools/call",
            "params": {
                "name": "blast_radius",
                "arguments": {
                    "changed_files": ["src/visible_target.js", "src/hidden_target.js"],
                    "limit": 1
                }
            }
        }))
        .send()
        .await
        .expect("query MCP HTTP blast_radius request failed");
    assert_eq!(query_response.status(), 200);
    let query_body: Value = query_response.json().await.unwrap();
    assert_eq!(
        query_body["result"]["isError"],
        json!(true),
        "restricted blast_radius must refuse global-score traversal: {query_body}"
    );

    let admin_total = admin["affected_symbol_count"]
        .as_u64()
        .expect("admin affected_symbol_count");
    assert_eq!(
        admin_total, 5,
        "admin fixture should include two visible and three hidden affected symbols: {admin}"
    );
    let refusal = query_body["result"]["content"][0]["text"]
        .as_str()
        .expect("restricted refusal text");
    assert!(
        refusal.contains("authorization-induced subgraph")
            && refusal.contains("refusing before seed resolution or traversal"),
        "restricted refusal must explain the safe boundary: {query_body}"
    );

    let admin_serialized = admin.to_string();
    assert!(
        admin_serialized.contains("hiddencaller"),
        "admin fixture must prove hidden affected rows exist: {admin}"
    );
    let visible_serialized = query_body.to_string();
    for hidden_marker in [
        "hidden_repo",
        "hidden_callers.js",
        "hiddenimpacttarget",
        "hiddencaller",
    ] {
        assert!(
            !visible_serialized.contains(hidden_marker),
            "query-scoped refusal leaked {hidden_marker}: {query_body}"
        );
    }
}

// ── Webhook integration tests ───────────────────────────────────────────

/// Compute HMAC-SHA256 signature in GitHub's `sha256=<hex>` format.
fn webhook_sign(body: &[u8], secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(body);
    let result = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(result))
}

/// Compute HMAC-SHA256 signature in Gitea's raw-hex format (no `sha256=` prefix).
fn webhook_sign_gitea(body: &[u8], secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

#[tokio::test]
async fn server_webhook_enqueues_job() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index once so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let secret = "webhook-test-secret-token-0123456789abcdef";
    let guard = helpers::server_guard::ServerGuard::start_with_webhook(&db_path, secret);
    let mcp_addr = guard.mcp_addr();

    let payload = json!({
        "repository": {
            "clone_url": "https://github.com/acme/api-service.git"
        },
        "ref": "refs/heads/main"
    });
    let body = serde_json::to_vec(&payload).unwrap();
    let sig = webhook_sign(&body, secret);

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("x-hub-signature-256", &sig)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("webhook POST failed");

    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert_eq!(text, "accepted");

    // Stop the daemon first so the jobs sidecar can be opened from a SINGLE
    // connection — opening a second JobQueue while the daemon runs risks the
    // SIGBUS-on-WAL-checkpoint the shared-queue design exists to avoid.
    drop(guard);

    // The webhook must actually ENQUEUE a job, not merely return 200/"accepted".
    let jobs_path = nestweaver_engine::sidecar_path(&db_path, ".jobs.sqlite");
    let depth = nestweaver_engine::jobs::JobQueue::open(&jobs_path)
        .expect("open jobs queue")
        .queue_depth()
        .expect("queue depth");
    let total = depth.pending + depth.running + depth.succeeded + depth.dead_letter;
    assert!(
        total >= 1,
        "webhook should have enqueued a job, got queue depth {depth:?}"
    );
}

#[tokio::test]
async fn server_webhook_gitea_enqueues_job() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index once so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let secret = "webhook-test-secret-token-0123456789abcdef";
    let guard = helpers::server_guard::ServerGuard::start_with_webhook(&db_path, secret);
    let mcp_addr = guard.mcp_addr();

    let payload = json!({
        "repository": {
            "clone_url": "https://gitea.example.com/acme/api-service.git"
        },
        "ref": "refs/heads/main"
    });
    let body = serde_json::to_vec(&payload).unwrap();
    // Gitea sends a raw-hex HMAC in x-gitea-signature (no `sha256=` prefix).
    let sig = webhook_sign_gitea(&body, secret);

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("x-gitea-signature", &sig)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("webhook POST failed");

    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert_eq!(text, "accepted");

    // Stop the daemon first so the jobs sidecar can be opened from a SINGLE
    // connection — opening a second JobQueue while the daemon runs risks the
    // SIGBUS-on-WAL-checkpoint the shared-queue design exists to avoid.
    drop(guard);

    // The webhook must actually ENQUEUE a job, not merely return 200/"accepted".
    let jobs_path = nestweaver_engine::sidecar_path(&db_path, ".jobs.sqlite");
    let depth = nestweaver_engine::jobs::JobQueue::open(&jobs_path)
        .expect("open jobs queue")
        .queue_depth()
        .expect("queue depth");
    let total = depth.pending + depth.running + depth.succeeded + depth.dead_letter;
    assert!(
        total >= 1,
        "webhook should have enqueued a job, got queue depth {depth:?}"
    );
}

#[tokio::test]
async fn server_webhook_rejects_invalid_sig() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start_with_webhook(
        &db_path,
        "correct-webhook-secret-0123456789",
    );
    let mcp_addr = guard.mcp_addr();

    let payload = json!({
        "repository": {
            "clone_url": "https://github.com/acme/api-service.git"
        }
    });
    let body = serde_json::to_vec(&payload).unwrap();
    // Sign with the wrong secret.
    let wrong_sig = webhook_sign(&body, "wrong-webhook-secret-0123456789");

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("x-hub-signature-256", &wrong_sig)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("webhook POST failed");

    assert_eq!(resp.status(), 401);
}

/// During secret rotation the server accepts BOTH the new secret and the
/// previous one (`--webhook-secret-old`), so an overlap window exists where a
/// provider still signing with the old secret is not rejected — the gap
/// Sourcegraph's single-secret model suffers. A payload signed with the OLD
/// secret must be accepted (200 + enqueued); a bogus secret still 401s.
#[tokio::test]
async fn server_webhook_dual_secret_rotation_accepts_old() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let new_secret = "new-webhook-secret-0123456789abcdef";
    let old_secret = "old-webhook-secret-fedcba9876543210";
    let guard = helpers::server_guard::ServerGuard::start_with_webhook_rotation(
        &db_path, new_secret, old_secret,
    );
    let mcp_addr = guard.mcp_addr();

    let payload = json!({
        "repository": { "clone_url": "https://github.com/acme/api-service.git" },
        "ref": "refs/heads/main"
    });
    let body = serde_json::to_vec(&payload).unwrap();
    let client = reqwest::Client::new();

    // Signed with the OLD secret — must still be accepted during the overlap.
    let old_sig = webhook_sign(&body, old_secret);
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("x-hub-signature-256", &old_sig)
        .header("content-type", "application/json")
        .body(body.clone())
        .send()
        .await
        .expect("webhook POST failed");
    assert_eq!(
        resp.status(),
        200,
        "old secret must be accepted mid-rotation"
    );
    assert_eq!(resp.text().await.unwrap(), "accepted");

    // A bogus secret is still rejected even with two valid secrets configured.
    let bogus_sig = webhook_sign(&body, "not-either-configured-secret");
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("x-hub-signature-256", &bogus_sig)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("webhook POST failed");
    assert_eq!(resp.status(), 401, "a non-matching secret must still 401");

    drop(guard);

    let jobs_path = nestweaver_engine::sidecar_path(&db_path, ".jobs.sqlite");
    let depth = nestweaver_engine::jobs::JobQueue::open(&jobs_path)
        .expect("open jobs queue")
        .queue_depth()
        .expect("queue depth");
    let total = depth.pending + depth.running + depth.succeeded + depth.dead_letter;
    assert!(
        total >= 1,
        "old-secret webhook should have enqueued a job, got {depth:?}"
    );
}

#[tokio::test]
async fn server_webhook_rejects_missing_sig() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let guard = helpers::server_guard::ServerGuard::start_with_webhook(
        &db_path,
        "my-webhook-secret-abcdef",
    );
    let mcp_addr = guard.mcp_addr();

    let payload = json!({
        "repository": {
            "clone_url": "https://github.com/acme/api-service.git"
        }
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("content-type", "application/json")
        .json(&payload)
        .send()
        .await
        .expect("webhook POST failed");

    // No signature header at all -> 401
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn server_webhook_rejects_bad_json() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());

    let secret = "my-webhook-secret-abcdef";
    let guard = helpers::server_guard::ServerGuard::start_with_webhook(&db_path, secret);
    let mcp_addr = guard.mcp_addr();

    let body = b"not valid json";
    let sig = webhook_sign(body, secret);

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/webhook"))
        .header("x-hub-signature-256", &sig)
        .header("content-type", "application/json")
        .body(body.to_vec())
        .send()
        .await
        .expect("webhook POST failed");

    assert_eq!(resp.status(), 400);
}

// ── Device-flow integration tests ───────────────────────────────────────

/// End-to-end OAuth 2.0 device grant (RFC 8628) over real HTTP: a developer
/// requests a code, polls before approval (authorization_pending), an admin
/// approves with the user code, and the next poll exchanges the device code for
/// the configured query token. This drives the same three endpoints as
/// `nestweaver_client::connect::device_flow_authenticate` without its
/// browser-open/stdin side effects; the client's poll-loop branch logic is
/// unit-tested separately in `nestweaver-client/src/connect.rs`.
#[tokio::test]
async fn server_device_flow_grants_query_token_after_admin_approval() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let auth_token = "device-flow-query-token-0123456789abcdef";
    let admin_token = "device-flow-admin-token-0123456789abcdef";
    let guard = helpers::server_guard::ServerGuard::start_with_admin_and_auth(
        &db_path,
        auth_token,
        admin_token,
    );
    let base = guard.mcp_addr();
    let client = reqwest::Client::new();

    // 1. Request a device + user code.
    let resp = client
        .post(format!("{base}/auth/device"))
        .json(&json!({}))
        .send()
        .await
        .expect("POST /auth/device failed");
    assert_eq!(resp.status(), 200);
    let device: Value = resp.json().await.unwrap();
    let device_code = device["device_code"]
        .as_str()
        .expect("device_code present")
        .to_string();
    let user_code = device["user_code"]
        .as_str()
        .expect("user_code present")
        .to_string();

    // 2. Poll before approval — must report authorization_pending (not 2xx).
    let resp = client
        .post(format!("{base}/auth/token"))
        .json(&json!({ "device_code": device_code }))
        .send()
        .await
        .expect("POST /auth/token (pending) failed");
    assert!(
        !resp.status().is_success(),
        "token poll before approval should not succeed"
    );
    let pending: Value = resp.json().await.unwrap();
    assert_eq!(pending["error"], json!("authorization_pending"));

    // 3. Approval is admin-gated: an unauthenticated approve must be rejected so
    // a developer can't self-approve their own grant.
    let resp = client
        .post(format!("{base}/auth/device/approve"))
        .json(&json!({ "user_code": user_code }))
        .send()
        .await
        .expect("POST /auth/device/approve (no token) failed");
    assert_eq!(
        resp.status(),
        401,
        "approve without admin token must be 401"
    );

    // 4. Admin approves the pending grant by user code.
    let resp = client
        .post(format!("{base}/auth/device/approve"))
        .bearer_auth(admin_token)
        .json(&json!({ "user_code": user_code }))
        .send()
        .await
        .expect("POST /auth/device/approve failed");
    assert_eq!(resp.status(), 200, "admin approval should succeed");

    // 5. Next poll exchanges the device code for the configured query token.
    let resp = client
        .post(format!("{base}/auth/token"))
        .json(&json!({ "device_code": device_code }))
        .send()
        .await
        .expect("POST /auth/token (granted) failed");
    assert_eq!(resp.status(), 200);
    let granted: Value = resp.json().await.unwrap();
    assert_eq!(
        granted["access_token"],
        json!(auth_token),
        "device flow must return the configured query token"
    );
}

// ── `server status` CLI integration tests ───────────────────────────────

/// `nestweaver server status` over the admin HTTP API: with the correct admin
/// token it renders the concise status summary; with a wrong token it maps the
/// 401 to a clear authentication error and a non-zero exit.
#[tokio::test]
async fn server_status_cli_happy_path_and_401() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let auth_token = "status-query-token-0123456789abcdef0123";
    let admin_token = "status-admin-token-0123456789abcdef0123";
    let guard = helpers::server_guard::ServerGuard::start_with_admin_and_auth(
        &db_path,
        auth_token,
        admin_token,
    );
    let url = guard.mcp_addr();

    // Happy path: correct admin token → exit 0, concise summary on stdout.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env_remove("NESTWEAVER_ADMIN_TOKEN")
        .args(["server", "status", "--url", &url, "--token", admin_token])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "server status should succeed with the admin token; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Connected to") && stdout.contains("Instance:"),
        "status summary missing expected fields; got: {stdout}"
    );

    // 401 mapping: wrong admin token → non-zero exit, clear auth error.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env_remove("NESTWEAVER_ADMIN_TOKEN")
        .args([
            "server",
            "status",
            "--url",
            &url,
            "--token",
            "wrong-admin-token-0123456789abcdef0123",
        ])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "server status with a wrong token should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("authentication failed"),
        "wrong token should map to an authentication error; got: {stderr}"
    );
}

/// nw-1105: `server status` over an HTTPS admin API whose certificate comes
/// from a private CA. Without the CA the error names `--ca-cert`; with
/// `--ca-cert` or `NESTWEAVER_CA_CERT` the command succeeds.
#[tokio::test]
async fn server_status_cli_trusts_a_private_ca_via_flag_or_env() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");

    let certs = generate_test_certs(dir.path());
    let admin_token = "status-admin-token-0123456789abcdef0123";
    let guard = helpers::server_guard::ServerGuard::start_with_tls_and_admin(
        &db_path,
        &certs.server_cert,
        &certs.server_key,
        "status-query-token-0123456789abcdef0123",
        admin_token,
    );
    let url = format!("https://127.0.0.1:{}", guard.mcp_port());
    let ca = certs.ca_cert.display().to_string();

    let status = |extra: &[&str], env_ca: Option<&str>| {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
        cmd.env_remove("NESTWEAVER_ADMIN_TOKEN")
            .env_remove("NESTWEAVER_CA_CERT")
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .args(["server", "status", "--url", &url, "--token", admin_token])
            .args(extra);
        if let Some(path) = env_ca {
            cmd.env("NESTWEAVER_CA_CERT", path);
        }
        cmd.output().unwrap()
    };

    // Without the CA: fails, and the error names the remedy.
    let output = status(&[], None);
    assert!(!output.status.success(), "private CA must not be trusted");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--ca-cert"), "remedy not named: {stderr}");

    // With --ca-cert.
    let output = status(&["--ca-cert", &ca], None);
    assert!(
        output.status.success(),
        "--ca-cert should trust the server; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Instance:"));

    // With NESTWEAVER_CA_CERT.
    let output = status(&[], Some(&ca));
    assert!(
        output.status.success(),
        "NESTWEAVER_CA_CERT should trust the server; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Instance:"));
}

#[tokio::test]
async fn export_graph_rejects_file_output() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index first (no daemon) so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);

    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");

    let mut client = NestWeaverDaemonClient::new(channel);

    let output_path = dir.path().join("export_output.cypher");
    let args_json = serde_json::to_string(&json!({
        "format": "cypher",
        "output": output_path.display().to_string(),
    }))
    .unwrap();

    let result = client.export_graph(JsonRequest { args_json }).await;

    assert!(result.is_err(), "expected PERMISSION_DENIED error");
    let status = result.unwrap_err();
    assert_eq!(
        status.code(),
        tonic::Code::PermissionDenied,
        "expected PERMISSION_DENIED, got {:?}: {}",
        status.code(),
        status.message()
    );

    assert!(
        !output_path.exists(),
        "export output file should NOT have been created in server mode"
    );
}

#[tokio::test]
async fn export_graph_rejects_msgpack_file_output() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Index first (no daemon) so the DB exists.
    let output = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let guard = helpers::server_guard::ServerGuard::start(&db_path);

    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("failed to connect to TCP gRPC server");

    let mut client = NestWeaverDaemonClient::new(channel);

    let output_path = dir.path().join("export_output.graph.msgpack");
    let args_json = serde_json::to_string(&json!({
        "format": "msgpack",
        "output": output_path.display().to_string(),
    }))
    .unwrap();

    let result = client.export_graph(JsonRequest { args_json }).await;

    assert!(result.is_err(), "expected PERMISSION_DENIED error");
    let status = result.unwrap_err();
    assert_eq!(
        status.code(),
        tonic::Code::PermissionDenied,
        "expected PERMISSION_DENIED, got {:?}: {}",
        status.code(),
        status.message()
    );

    assert!(
        !output_path.exists(),
        "msgpack export output file should NOT have been created in server mode"
    );
}

// ── Hybrid (local + server) end-to-end tests ────────────────────────────────
//
// These exercise `nestweaver_client::HybridClient` against TWO real daemons:
// a local daemon (reached over its Unix socket via `DaemonClient`) and a
// `--server` daemon (reached over authenticated gRPC via an `UpstreamHandle`).
// Each daemon indexes a different repo into a different DB, so a genuine merge
// must combine both sources. Tokens are always >= 32 bytes (`HYBRID_TOKEN`).

/// MUST-HAVE: a real local+server MERGE. Repo A is indexed into an
/// authenticated server; a *different* repo B into a separate local daemon. A
/// `brain_search` routed through `HybridClient` (upstream mode = Merge) must
/// report BOTH `"local"` and `"server"` in `_meta.sources` (never `"upstream"`)
/// and the merged results must contain the server-only symbol — proving data
/// actually flowed across the boundary rather than the sources label being
/// cosmetic.
#[tokio::test]
async fn hybrid_brain_search_merge_combines_local_and_server_sources() {
    let dir = tempfile::tempdir().unwrap();

    // Server side: repo A in its own subdir/DB (separate `server.port`).
    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[(
            "main.js",
            "function serverfn(x) { return x; }\nfunction sharedfn(x) { return x; }",
        )],
    );
    index_repo(&server_repo, &db_server);

    // Local side: repo B in its own subdir/DB.
    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[(
            "main.js",
            "function localfn(x) { return x; }\nfunction sharedfn(x) { return x; }",
        )],
    );
    index_repo(&local_repo, &db_local);

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "server", &server.grpc_addr(), HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start_with_config(&db_local, &cfg_path);

    let mut local = connect_local(&db_local).await;

    // The typed local transport must preserve the display-independent total.
    let local_small = local
        .inner_mut()
        .search(BrainSearchRequest {
            query: "fn".to_string(),
            limit: 1,
            response_format: None,
            include_bodies: false,
            prf: false,
            rerank: false,
            root: None,
        })
        .await
        .expect("typed local brain_search limit=1")
        .into_inner();
    let local_large = local
        .inner_mut()
        .search(BrainSearchRequest {
            query: "fn".to_string(),
            limit: 20,
            response_format: None,
            include_bodies: false,
            prf: false,
            rerank: false,
            root: None,
        })
        .await
        .expect("typed local brain_search limit=20")
        .into_inner();
    assert_eq!(local_small.total_matches_relation, "eq");
    assert_eq!(local_large.total_matches_relation, "eq");
    assert_eq!(local_small.total_matches, local_large.total_matches);
    assert_eq!(local_small.returned_matches, 1);
    assert!(local_small.truncated);
    assert_eq!(local_large.returned_matches, local_large.total_matches);
    assert!(!local_large.truncated);

    let upstream = merge_upstream(server.grpc_addr(), HYBRID_TOKEN);
    let mut hybrid = HybridClient::from_parts(local, vec![upstream]);

    // A source-side display cap makes the hybrid union a conservative lower
    // bound even when the rows returned by both sources happen to be unique.
    let merged_small = hybrid
        .query("brain_search", &json!({ "query": "fn", "limit": 1 }))
        .await
        .expect("hybrid brain_search lower-bound merge query");
    assert_eq!(merged_small["total_matches_relation"], "gte");
    assert_eq!(
        merged_small["returned_matches"].as_u64(),
        merged_small["results"]
            .as_array()
            .map(|rows| rows.len() as u64)
    );
    assert_eq!(merged_small["truncated"], true);
    assert_eq!(
        merged_small["returned_matches"], 1,
        "the final symbol cap applies across both tiers"
    );
    assert_eq!(merged_small["limit_per_kind"], 1);
    assert!(merged_small["total_matches"].as_u64().is_some());

    // With both sources complete, RRF dedup has the complete union and may
    // report an exact total without summing overlapping source totals.
    let merged_large = hybrid
        .query("brain_search", &json!({ "query": "fn", "limit": 20 }))
        .await
        .expect("hybrid brain_search exact merge query");
    assert_eq!(merged_large["total_matches_relation"], "eq");
    assert_eq!(
        merged_large["total_matches"].as_u64(),
        merged_large["results"]
            .as_array()
            .map(|rows| rows.len() as u64)
    );
    assert_eq!(
        merged_large["returned_matches"],
        merged_large["total_matches"]
    );
    assert_eq!(merged_large["truncated"], false);

    // `serverfn` exists ONLY on the server. If it shows up in the merged
    // response, the server query genuinely contributed.
    let resp = hybrid
        .query("brain_search", &json!({ "query": "serverfn", "limit": 20 }))
        .await
        .expect("hybrid brain_search merge query");

    let sources = meta_sources(&resp);
    assert!(
        sources.iter().any(|s| s == "local"),
        "merge sources must include 'local'; got {sources:?} in {resp}"
    );
    assert!(
        sources.iter().any(|s| s == "server"),
        "merge sources must include 'server'; got {sources:?} in {resp}"
    );
    assert!(
        !sources.iter().any(|s| s == "upstream"),
        "sources must label the remote 'server', never 'upstream'; got {sources:?}"
    );
    assert!(
        resp.to_string().contains("serverfn"),
        "merged results must contain the server-only symbol 'serverfn' \
         (proof the server side contributed); got {resp}"
    );
    assert_eq!(resp["total_matches_relation"], "eq");
    assert_eq!(resp["returned_matches"], resp["total_matches"]);
    assert_eq!(resp["truncated"], false);

    // Honesty fields must survive the federated merge. Both tiers are
    // keyword/BM25-only and report `semantic_applied: false` with an empty
    // `degraded_components`; the merged response a real hybrid caller
    // receives must carry both, not drop them. Dropping them re-introduces
    // exactly the ambiguity the fields exist to remove: a caller could not
    // tell "no semantic leg ran" from "this path does not implement the
    // field" from "the server is older than the field".
    assert_eq!(
        resp["semantic_applied"],
        json!(false),
        "merged hybrid brain_search must report semantic_applied (both tiers are \
         BM25-only, so the merged answer had no semantic leg); got {resp}"
    );
    assert_eq!(
        resp["degraded_components"],
        json!([]),
        "merged hybrid brain_search must report degraded_components; neither tier \
         degraded anything, so the merged union is empty; got {resp}"
    );

    // Symmetry: a local-only symbol must also surface through the same merge,
    // with both sources still labelled.
    let resp_local = hybrid
        .query("brain_search", &json!({ "query": "localfn", "limit": 20 }))
        .await
        .expect("hybrid brain_search merge query (local symbol)");
    let sources_local = meta_sources(&resp_local);
    assert!(
        sources_local.iter().any(|s| s == "local") && sources_local.iter().any(|s| s == "server"),
        "merge for a local-only symbol must still report both sources; got {sources_local:?}"
    );
    assert!(
        resp_local.to_string().contains("localfn"),
        "merged results must contain the local-only symbol 'localfn'; got {resp_local}"
    );

    // Exercise the real non-JSON CLI renderer through daemon + configured
    // merge routing. A hybrid result must never claim it is a substring
    // fallback merely because its engine is not the single-source "bm25".
    // Retry-bound the CLI probe: even with the generous upstream timeout, a
    // transient ejection under CI load may yield a local-only first answer;
    // the circuit breaker re-probes and recovers, so the hybrid path must
    // appear within a bounded number of attempts.
    let mut stdout = String::new();
    for attempt in 1..=10 {
        let cli = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"))
            .args([
                "brain",
                "search",
                "fn",
                "--db",
                &db_local.display().to_string(),
                "--config",
                &cfg_path.display().to_string(),
            ])
            .current_dir(dir.path())
            // This probe exercises the DAEMON + hybrid routing path. CI's
            // test job exports NESTWEAVER_NO_DAEMON=1, which (with Actions'
            // runner context) activates the no-daemon bypass — and the
            // direct path never federates, so the probe would see local-only
            // results forever. Strip the bypass for this subprocess.
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .output()
            .expect("run real hybrid text-mode CLI search");
        assert!(
            cli.status.success(),
            "hybrid text-mode CLI failed: {}",
            String::from_utf8_lossy(&cli.stderr)
        );
        stdout = String::from_utf8_lossy(&cli.stdout).into_owned();
        if stdout.contains("Brain search (hybrid)") {
            break;
        }
        let stderr = String::from_utf8_lossy(&cli.stderr);
        assert!(
            attempt < 10,
            "hybrid text output must identify the hybrid engine after {attempt} attempt(s):\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        );
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    assert!(
        stdout.contains("Brain search (hybrid)"),
        "hybrid text output must identify the hybrid engine: {stdout}"
    );
    assert!(
        !stdout.contains("substring fallback"),
        "hybrid text output must not claim substring fallback: {stdout}"
    );
}

/// MUST-HAVE: the honesty fields survive the STRUCTURED federated merge.
///
/// `brain_context` (and `project_context`) go through
/// `merge_structured_results`, which rebuilds the `connected`-schema envelope
/// field by field. Every field it does not re-add deliberately is dropped.
/// Unlike `brain_search`, these tools DO have a semantic leg, so
/// `semantic_applied` / `degraded_components` carry real information here: a
/// caller has to be able to tell "the semantic leg ran" from "it did not" from
/// "this path never reports it". Dropping them in the merge silently converts
/// the first two into the third.
///
/// This runs against the real two-daemon federated path (local UDS daemon +
/// authenticated gRPC server, `HybridClient` in Merge mode), not a hand-built
/// literal, and first proves both tiers really contributed by checking that
/// the merged `connected` payload carries symbols that exist on only one side.
#[tokio::test]
async fn hybrid_brain_context_merge_preserves_honesty_fields() {
    let dir = tempfile::tempdir().unwrap();

    // Server side: repo A. `sharedctxfn` is the seed both tiers can resolve;
    // `serverctxfn` exists ONLY here.
    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[(
            "main.js",
            "function serverctxfn(x) { return x; }\n\
             function sharedctxfn(x) { return serverctxfn(x); }",
        )],
    );
    index_repo(&server_repo, &db_server);

    // Local side: repo B. `localctxfn` exists ONLY here.
    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[(
            "main.js",
            "function localctxfn(x) { return x; }\n\
             function sharedctxfn(x) { return localctxfn(x); }",
        )],
    );
    index_repo(&local_repo, &db_local);

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "server", &server.grpc_addr(), HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start_with_config(&db_local, &cfg_path);

    let local = connect_local(&db_local).await;
    let upstream = merge_upstream(server.grpc_addr(), HYBRID_TOKEN);
    let mut hybrid = HybridClient::from_parts(local, vec![upstream]);

    let resp = hybrid
        .query(
            "brain_context",
            &json!({ "seeds": ["sharedctxfn"], "token_budget": 4000 }),
        )
        .await
        .expect("hybrid brain_context merge query");

    // Proof this is the STRUCTURED merge path and that both tiers contributed:
    // the `connected` schema survived, and it carries a symbol from each side.
    assert!(
        resp.get("connected").and_then(Value::as_array).is_some(),
        "brain_context merge must keep the structured `connected` schema; got {resp}"
    );
    let sources = meta_sources(&resp);
    assert!(
        sources.iter().any(|s| s == "local") && sources.iter().any(|s| s == "server"),
        "structured merge must report both sources; got {sources:?} in {resp}"
    );
    let payload = resp["connected"].to_string();
    assert!(
        payload.contains("serverctxfn"),
        "merged `connected` must contain the server-only symbol (proof the server \
         tier contributed to the structured merge); got {resp}"
    );
    assert!(
        payload.contains("localctxfn"),
        "merged `connected` must contain the local-only symbol; got {resp}"
    );

    // The honesty fields themselves. Both tiers report them (the daemon's
    // GetContext response and the local in-process dispatch both always emit
    // both keys), so the merge must too — an ABSENT field on a merged response
    // has to keep meaning "no tier reported it / older server", which is a
    // different statement from `false`.
    assert!(
        resp.get("semantic_applied").is_some(),
        "structured merge must carry `semantic_applied`; dropping it makes a merged \
         brain_context indistinguishable from a server that never reports it; got {resp}"
    );
    assert!(
        resp.get("degraded_components").is_some(),
        "structured merge must carry `degraded_components`; got {resp}"
    );

    // Neither daemon has an embedding model available, so on both tiers the
    // semantic leg was requested and could not run: each reports
    // `semantic_applied: false` with `degraded_components: ["semantic"]`.
    //
    // That makes this the load-bearing case rather than a trivial one: a REAL
    // degradation, produced by two real daemons, has to survive the rebuild of
    // the envelope instead of being dropped. This is exactly what a caller
    // loses when the structured merge drops these fields — the merged answer is
    // lexically ranked, and it has to say so.
    //
    // What this assertion does NOT prove: that the union deduplicates. A
    // one-element `["semantic"]` is the expected output whether both tiers
    // reported it (the case here, by construction — `weight_semantic` defaults
    // non-zero and `semantic_requested` does not depend on the store holding
    // vectors) or only one did. The dedup and union-ordering rules are proven
    // in `merge_structured_degraded_components_unions_and_dedupes`
    // (nestweaver-federation), which can drive distinct per-tier inputs
    // directly; this test proves the fields survive the real federated path.
    assert_eq!(
        resp["semantic_applied"],
        json!(false),
        "neither tier applied a semantic leg, so the AND across tiers is false; got {resp}"
    );
    assert_eq!(
        resp["degraded_components"],
        json!(["semantic"]),
        "both tiers degraded the semantic component; the merged answer must report it \
         exactly once (deduplicated union, documented vocabulary); got {resp}"
    );
}

/// nw-969: a fallback-mode upstream turns a local not-found status into an Ok
/// payload. That payload must be a `not_found` envelope carrying the bare
/// engine sentence (with the `nestweaver investigate` hint), never a
/// `brain_context` result shape (no `connected`), so the CLI cannot fail with
/// `missing field connected`. Merge mode and a daemon-only client keep the
/// error route.
#[tokio::test]
async fn hybrid_brain_context_fallback_miss_is_a_not_found_payload_not_a_context_result() {
    let dir = tempfile::tempdir().unwrap();

    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[(
            "main.js",
            "function serverctxfn(x) { return x; }\n\
             function sharedctxfn(x) { return serverctxfn(x); }",
        )],
    );
    index_repo(&server_repo, &db_server);

    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[(
            "main.js",
            "function localctxfn(x) { return x; }\n\
             function sharedctxfn(x) { return localctxfn(x); }",
        )],
    );
    index_repo(&local_repo, &db_local);

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "server", &server.grpc_addr(), HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start_with_config(&db_local, &cfg_path);

    let local = connect_local(&db_local).await;
    let fallback = UpstreamHandle::from_config(&UpstreamConfig {
        name: Some("server".to_string()),
        url: server.grpc_addr(),
        token: Some(HYBRID_TOKEN.to_string()),
        mode: RoutingMode::Fallback,
        repos: vec![],
        timeout: "15s".to_string(),
        fallback_timeout: Some("15s".into()),
        vault_mappings: Default::default(),
        ca_cert: None,
    })
    .expect("build fallback upstream handle");
    let mut hybrid = HybridClient::from_parts(local, vec![fallback]);

    // The seed resolves on neither tier.
    let payload = hybrid
        .query(
            "brain_context",
            &json!({ "seeds": ["zzzqqqxx"], "token_budget": 4000 }),
        )
        .await
        .expect("a fallback-mode miss is an Ok not_found payload");
    assert_eq!(
        payload["status"],
        json!("not_found"),
        "fallback miss must be a not_found payload; got {payload}"
    );
    assert!(
        payload.get("connected").is_none(),
        "a not_found payload must not look like a brain_context result; got {payload}"
    );
    let message = payload["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("nestweaver investigate"),
        "message must carry the investigate hint; got {payload}"
    );
    assert!(
        message.contains("No seeds resolved"),
        "message must be the engine sentence; got {payload}"
    );
    assert!(
        !message.contains("status:") && !message.contains("RPC failed"),
        "message must not carry the tonic Status Display wrapper; got {message:?}"
    );

    // Counterweight: a resolvable seed is a real context result.
    let found = hybrid
        .query(
            "brain_context",
            &json!({ "seeds": ["sharedctxfn"], "token_budget": 4000 }),
        )
        .await
        .expect("fallback brain_context for a resolvable seed");
    assert!(
        found
            .get("connected")
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty()),
        "resolvable seed must return a non-empty `connected`; got {found}"
    );
    assert_ne!(found.get("status"), Some(&json!("not_found")));

    // Error route unchanged: a daemon-only client and a merge-mode client
    // both surface the miss as an Err, not an Ok payload.
    let mut local_only = HybridClient::from_parts(connect_local(&db_local).await, vec![]);
    assert!(
        local_only
            .query(
                "brain_context",
                &json!({ "seeds": ["zzzqqqxx"], "token_budget": 4000 }),
            )
            .await
            .is_err(),
        "daemon-only miss must stay an Err"
    );
    let mut merge = HybridClient::from_parts(
        connect_local(&db_local).await,
        vec![merge_upstream(server.grpc_addr(), HYBRID_TOKEN)],
    );
    assert!(
        merge
            .query(
                "brain_context",
                &json!({ "seeds": ["zzzqqqxx"], "token_budget": 4000 }),
            )
            .await
            .is_err(),
        "merge-mode miss must stay an Err"
    );
}

/// ATTEMPT: two-tier `blast_radius`. The local daemon indexes a file under
/// `local/`, the server a file under `server/`. With both paths in
/// `changed_files`, the two-tier response must carry a populated `local_impact`
/// (local changed symbols) AND a server-sourced `org_wide_impact` whose results
/// survive the same-repo dedup (distinct path prefixes) — i.e. both tiers
/// populated with real data, with the org tier genuinely reached over
/// authenticated gRPC.
#[tokio::test]
async fn hybrid_blast_radius_two_tier_populates_both_tiers() {
    let dir = tempfile::tempdir().unwrap();

    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[("server/main.js", "function serverimpactfn(x) { return x; }")],
    );
    index_repo(&server_repo, &db_server);

    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[("local/main.js", "function localimpactfn(x) { return x; }")],
    );
    index_repo(&local_repo, &db_local);

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start(&db_local);

    let local = connect_local(&db_local).await;
    let upstream = merge_upstream(server.grpc_addr(), HYBRID_TOKEN);
    let mut hybrid = HybridClient::from_parts(local, vec![upstream]);

    let resp = hybrid
        .query(
            "blast_radius",
            &json!({ "changed_files": ["local/main.js", "server/main.js"], "max_depth": 3 }),
        )
        .await
        .expect("hybrid blast_radius two-tier query");

    assert_eq!(
        resp["tier"], "two_tier",
        "blast_radius through the hybrid client must produce a two-tier response; got {resp}"
    );

    // Local tier populated with the local repo's changed symbol.
    let local_changed = resp["local_impact"]["changed_symbols"]
        .as_array()
        .expect("local_impact.changed_symbols array");
    assert!(
        !local_changed.is_empty(),
        "local_impact must contain the local changed symbol; got {}",
        resp["local_impact"]
    );
    assert!(
        resp["local_impact"].to_string().contains("localimpactfn"),
        "local_impact should reference 'localimpactfn'; got {}",
        resp["local_impact"]
    );

    // Org tier genuinely reached the authenticated server (not the
    // "unavailable" fallback) and carries the server repo's symbol.
    assert_eq!(
        resp["org_wide_impact"]["source_server"], "server",
        "org_wide_impact must be attributed to the 'server' upstream; got {}",
        resp["org_wide_impact"]
    );
    assert!(
        resp["org_wide_impact"].get("status").is_none(),
        "org_wide_impact must NOT be the 'unavailable' fallback — the server tier \
         must be reached; got {}",
        resp["org_wide_impact"]
    );
    let org_changed = resp["org_wide_impact"]["results"]["changed_symbols"]
        .as_array()
        .expect("org_wide_impact.results.changed_symbols array");
    assert!(
        !org_changed.is_empty(),
        "org_wide_impact.results must contain the server's changed symbol (survives \
         same-repo dedup via distinct path prefix); got {}",
        resp["org_wide_impact"]
    );
    assert!(
        resp["org_wide_impact"]
            .to_string()
            .contains("serverimpactfn"),
        "org_wide_impact should reference the server-only 'serverimpactfn'; got {}",
        resp["org_wide_impact"]
    );

    let sources = meta_sources(&resp);
    assert!(
        sources.iter().any(|s| s == "local") && sources.iter().any(|s| s == "server"),
        "two-tier response must report both 'local' and 'server' sources; got {sources:?}"
    );
}

/// nw-428 review round 4. `hybrid_blast_radius_two_tier_populates_both_tiers`
/// (above) proves the two-tier merge works for a `repo` filter that resolves
/// on BOTH sides; this is the exact scenario that regressed and the fix's
/// whole point — a `repo` selector that resolves at the SERVER (real,
/// org-wide) but NOT at the local daemon (simply not indexed here). Before
/// nw-428 review round 3's fix, `client.query_local(...).await?` propagated
/// the local daemon's refusal unconditionally, killing the entire two-tier
/// response (local AND org-wide) before upstream was ever asked — this test
/// drives that exact failure over REAL gRPC (real local daemon, real
/// authenticated upstream server) rather than only the standalone-detector
/// unit tests in `nestweaver-client/src/hybrid.rs`, which prove the string/
/// tool-name matching logic but not that the `match ... Err(error) => ...`
/// wiring in `two_tier_query` is reachable and produces a well-formed merge
/// under real gRPC conditions.
///
/// Reuses the same two-repo layout as the sibling test above (server indexes
/// `repo_a`, local indexes `repo_b`), but scopes the query to `repo_a`'s own
/// absolute path — which only the SERVER'S index actually contains, so the
/// LOCAL daemon's `resolve_repo_filter` fails while the SERVER'S succeeds.
#[tokio::test]
async fn hybrid_blast_radius_two_tier_degrades_local_when_repo_only_resolves_upstream() {
    let dir = tempfile::tempdir().unwrap();

    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[("server/main.js", "function serverimpactfn(x) { return x; }")],
    );
    index_repo(&server_repo, &db_server);

    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[("local/main.js", "function localimpactfn(x) { return x; }")],
    );
    index_repo(&local_repo, &db_local);

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start(&db_local);

    let local = connect_local(&db_local).await;
    let upstream = merge_upstream(server.grpc_addr(), HYBRID_TOKEN);
    let mut hybrid = HybridClient::from_parts(local, vec![upstream]);

    // `repo_a`'s absolute path resolves via `resolve_repo_selector`'s
    // exact-root-path leg — real and resolvable at the SERVER (which indexed
    // it), absent from the LOCAL daemon's index (which only has `repo_b`).
    let repo_a_path = server_repo.display().to_string();
    // Exercise the actual error mapper and wire metadata under concurrency.
    // The MCP unit test separately forces eight followers with a barrier;
    // this process test does not assume a particular server scheduling order.
    let channel = tonic::transport::Channel::from_shared(_local_guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let mut client = NestWeaverDaemonClient::new(channel.clone());
        let args_json = json!({
            "changed_files": ["server/main.js"],
            "max_depth": 3,
            "repo": repo_a_path,
        })
        .to_string();
        calls.spawn(async move {
            client
                .blast_radius(JsonRequest { args_json })
                .await
                .unwrap_err()
        });
    }
    while let Some(result) = calls.join_next().await {
        let status = result.unwrap();
        assert_eq!(
            status
                .metadata()
                .get(nestweaver_engine::node_scope::NW_ERROR_CODE_METADATA_KEY)
                .and_then(|value| value.to_str().ok()),
            Some(nestweaver_engine::node_scope::REPO_FILTER_UNRESOLVED_CODE),
            "every concurrent wire response must preserve the typed code: {status}"
        );
    }
    // The hybrid query below exercises the production client decoder and
    // proves the unresolved local scope still permits a healthy upstream tier.
    let resp = hybrid
        .query(
            "blast_radius",
            &json!({
                "changed_files": ["server/main.js"],
                "max_depth": 3,
                "repo": repo_a_path,
            }),
        )
        .await
        .expect(
            "an unresolvable-LOCALLY repo filter must still produce a two-tier response, \
             not a hard error — the whole point of this fix",
        );

    assert_eq!(
        resp["tier"], "two_tier",
        "the local resolution failure must degrade-and-continue to a two-tier merge, \
         not collapse to a bare error; got {resp}"
    );

    // LOCAL tier: degraded and disclosed, not silently empty and not a
    // fully-populated "0 affected, safe to change" answer.
    let local_impact = &resp["local_impact"];
    assert_eq!(
        local_impact["status"], "partial",
        "the local tier could not resolve `repo` at all, so it must self-report partial, \
         not complete; got {local_impact}"
    );
    assert_eq!(
        local_impact["gate_state"], "degraded-unknown",
        "got {local_impact}"
    );
    let local_notifications = local_impact["notifications"]
        .as_array()
        .expect("local_impact.notifications array");
    assert!(
        local_notifications
            .iter()
            .any(|n| n["descriptor"] == "repo-filter-unresolved-locally"),
        "local_impact must name WHY it degraded; got {local_impact}"
    );

    // ORG tier: genuinely reached and populated — the property this fix
    // exists to preserve. Before the fix, the request never left the
    // process: `query_local`'s `Err` was `?`-propagated, so `two_tier_query`
    // returned before upstream was ever asked.
    assert_eq!(
        resp["org_wide_impact"]["source_server"], "server",
        "org_wide_impact must be attributed to the 'server' upstream; got {}",
        resp["org_wide_impact"]
    );
    assert!(
        resp["org_wide_impact"].get("status").is_none(),
        "org_wide_impact must NOT be the 'unavailable' fallback — the server tier \
         must actually have been reached; got {}",
        resp["org_wide_impact"]
    );
    let org_changed = resp["org_wide_impact"]["results"]["changed_symbols"]
        .as_array()
        .expect("org_wide_impact.results.changed_symbols array");
    assert!(
        !org_changed.is_empty(),
        "org_wide_impact.results must contain the server's real changed symbol — \
         `repo_a` resolves there even though it never resolved locally; got {}",
        resp["org_wide_impact"]
    );
    assert!(
        resp["org_wide_impact"]
            .to_string()
            .contains("serverimpactfn"),
        "org_wide_impact should reference the server-only 'serverimpactfn'; got {}",
        resp["org_wide_impact"]
    );
}

/// ATTEMPT: cross-boundary `flow_trace` continuation. The same repo is indexed
/// into both daemons so symbol `canonical_id`s line up across them (they are
/// URL-derived). `flow_trace_with_stitching` runs the trace locally, then sends
/// a `FlowTraceContinue` RPC to the authenticated server for the boundary
/// symbol and stitches the returned spans back into the tree. We assert the
/// stitched result gained server-sourced nodes (`source: "server:server"`),
/// proving the continuation returned a non-empty result across the boundary.
#[tokio::test]
async fn hybrid_flow_trace_continue_stitches_server_spans() {
    let dir = tempfile::tempdir().unwrap();

    // One repo, indexed into both DBs => matching canonical_ids on both sides.
    let repo = dir.path().join("flowrepo");
    write_repo_files(
        &repo,
        &[(
            "main.js",
            "function serverfn(x) { return serverhelper(x); }\n\
             function serverhelper(y) { return y + 1; }",
        )],
    );
    let db_server = dir.path().join("server").join("server.lbug");
    let db_local = dir.path().join("local").join("local.lbug");
    index_repo(&repo, &db_server);
    index_repo(&repo, &db_local);

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start(&db_local);

    let mut local = connect_local(&db_local).await;

    // Pull the entry symbol's canonical_id from the local trace; the same id
    // resolves on the server because both indexed the same repo URL.
    let ft_args = serde_json::to_string(&json!({ "symbol": "serverfn", "max_depth": 5 })).unwrap();
    let ft_resp = local
        .inner_mut()
        .flow_trace(JsonRequest { args_json: ft_args })
        .await
        .expect("local flow_trace RPC")
        .into_inner();
    let ft: Value = serde_json::from_str(&ft_resp.result_json).expect("flow_trace JSON");
    let entry_cid = ft["tree"]["canonical_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("flow_trace tree must carry a canonical_id; got {ft}"))
        .to_string();
    // The local trace must have followed the in-repo call edge.
    assert!(
        ft["tree"]["children"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "local flow_trace should follow serverfn -> serverhelper; got {ft}"
    );

    let upstream = merge_upstream(server.grpc_addr(), HYBRID_TOKEN);
    let mut hybrid = HybridClient::from_parts(local, vec![upstream]);

    let boundary = TraceBoundary {
        canonical_id: entry_cid,
        name: "serverfn".to_string(),
        parent_path: vec![],
    };
    let params = json!({ "symbol": "serverfn", "max_depth": 5 });
    let stitched = flow_trace_with_stitching(&mut hybrid, &params, std::slice::from_ref(&boundary))
        .await
        .expect("flow_trace_with_stitching");

    let serialized = stitched.to_string();
    assert!(
        serialized.contains("server:server"),
        "stitched trace must contain server-sourced nodes (source = \"server:server\"), \
         proving FlowTraceContinue returned a non-empty continuation across the boundary; \
         got {stitched}"
    );
    // The server continuation walked the call graph (serverfn -> serverhelper),
    // so the stitched-in server subtree carries serverhelper.
    assert!(
        serialized.matches("serverhelper").count() >= 2,
        "server continuation should re-walk serverfn -> serverhelper and stitch it in \
         (expected serverhelper both locally and from the server); got {stitched}"
    );

    let sources = meta_sources(&stitched);
    assert!(
        sources.iter().any(|s| s == "local") && sources.iter().any(|s| s == "server"),
        "stitched flow_trace must report both 'local' and 'server' sources; got {sources:?}"
    );
}

/// Stronger sibling of `hybrid_flow_trace_continue_stitches_server_spans`:
/// two GENUINELY DISTINCT repos and EMPTY explicit boundaries, so the
/// cross-repo boundary must be AUTO-detected by `detect_boundaries_in_trace`.
///
/// Setup: the `caller` repo (entryfn -> midfn) is indexed only into the local
/// DB; the `callee` repo (remotefn -> remotehelper) is indexed only into the
/// server DB. The cross-repo linker's output is simulated by copying the
/// callee's `remotefn` Symbol verbatim into the local DB (preserving its
/// foreign `repo_uid` and real `canonical_id` byte-for-byte — canonical_ids
/// embed a repo-URL hash, so recomputing would break cross-boundary matching)
/// with NO outgoing CALLS edges, plus a `CROSS_REPO_LINK` midfn -> stub.
/// That makes the stub satisfy every auto-detection condition: a leaf, a
/// non-empty `repo_uid` different from the trace root's, a non-empty
/// `canonical_id`, and a `repo_uid` absent from the local daemon's repo set.
///
/// `flow_trace_with_stitching` is called with `&[]` boundaries; the stitched
/// result must contain a `server:server` span AND `remotehelper` — the server
/// resolved the boundary via `symbol_by_canonical_id` and continued into the
/// callee's REAL call graph, which the local index has never seen.
#[tokio::test]
async fn hybrid_flow_trace_auto_detects_cross_repo_boundary() {
    let dir = tempfile::tempdir().unwrap();

    // Two distinct repos => distinct repo URLs => distinct repo_uids and
    // distinct canonical_id repo-hashes.
    let caller = dir.path().join("caller");
    write_repo_files(
        &caller,
        &[(
            "main.js",
            "function entryfn(x) { return midfn(x); }\n\
             function midfn(y) { return y; }",
        )],
    );
    let callee = dir.path().join("callee");
    write_repo_files(
        &callee,
        &[(
            "lib.js",
            "function remotefn(x) { return remotehelper(x); }\n\
             function remotehelper(y) { return y + 1; }",
        )],
    );

    let db_server = dir.path().join("server").join("server.lbug");
    let db_local = dir.path().join("local").join("local.lbug");
    // Indexer output is kept in memory solely for the nw-043 forensic dump on
    // the (never-reproduced) isolation-anomaly path below; no cost otherwise.
    let server_index_output = index_repo(&callee, &db_server);
    let local_index_output = index_repo(&caller, &db_local);

    // All direct GraphStore access happens strictly BEFORE any daemon serves
    // these DBs (the daemon is the sole writer once running). The block scopes
    // the store handles so they drop before the ServerGuards start.
    let local_repo_uids: std::collections::HashSet<String> = {
        // Read the REAL callee Symbol from the server DB — its canonical_id
        // and repo_uid must cross the boundary byte-for-byte.
        let server_store =
            nestweaver_store::GraphStore::open_read_only(&db_server).expect("open db_server");
        let remotefn = server_store
            .lookup_symbols_by_name("remotefn")
            .expect("lookup remotefn")
            .into_iter()
            .next()
            .expect("server DB must contain remotefn");
        assert!(
            remotefn
                .canonical_id
                .as_deref()
                .is_some_and(|c| !c.is_empty()),
            "indexed remotefn must carry a non-empty canonical_id; got {remotefn:?}"
        );
        drop(server_store);

        let local_store = nestweaver_store::GraphStore::open(&db_local).expect("open db_local");
        let midfn = local_store
            .lookup_symbols_by_name("midfn")
            .expect("lookup midfn")
            .into_iter()
            .next()
            .expect("local DB must contain midfn");
        assert_ne!(
            midfn.repo_uid, remotefn.repo_uid,
            "the two fixture repos must be genuinely distinct"
        );

        // Inject the unresolved cross-repo stub: the callee Symbol copied
        // verbatim (foreign repo_uid + real canonical_id, no outgoing CALLS
        // edges => a leaf in the local trace), linked from midfn.
        local_store.insert_symbol(&remotefn).expect("insert stub");
        local_store
            .insert_cross_repo_link(&midfn.uid, &remotefn.uid, 0.9, "shared-symbol")
            .expect("insert CROSS_REPO_LINK");

        let uids: std::collections::HashSet<String> = local_store
            .list_repos(None)
            .expect("list local repos")
            .into_iter()
            .map(|r| r.uid)
            .collect();
        // The stub's repo_uid must be foreign to the local index. This tripped
        // exactly once (nw-043, 1-in-54) and never reproduced; if it recurs,
        // capture everything needed to classify the anomaly BEFORE panicking:
        //   durable mis-write  -> row still present on fresh re-open
        //   transient read     -> row absent on fresh re-open
        //   test-env confusion -> dir listings / indexer logs show it
        if uids.contains(&remotefn.repo_uid) {
            // Forensic re-list on the ORIGINAL handle (with full row detail).
            let full_rows = local_store.list_repos(None).expect("forensic re-list");
            let relist: Vec<String> = full_rows
                .iter()
                .map(|r| {
                    format!(
                        "uid={} url={} root_path={:?} sha={}",
                        r.uid, r.url, r.root_path, r.indexed_sha
                    )
                })
                .collect();
            // Drop the writer handle, then re-open fresh to discriminate
            // durable vs transient.
            drop(local_store);
            let reopened =
                nestweaver_store::GraphStore::open_read_only(&db_local).expect("forensic re-open");
            let reopened_uids: Vec<String> = reopened
                .list_repos(None)
                .expect("forensic re-open list")
                .into_iter()
                .map(|r| r.uid)
                .collect();
            let ls = |p: &std::path::Path| -> String {
                std::fs::read_dir(p.parent().unwrap())
                    .map(|d| {
                        d.filter_map(|e| e.ok())
                            .map(|e| {
                                format!(
                                    "{:?} {}b",
                                    e.file_name(),
                                    e.metadata().map(|m| m.len()).unwrap_or(0)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_else(|e| e.to_string())
            };
            panic!(
                "nw-043 RECURRENCE — foreign repo row in local store.\n\
                 expected-foreign uid: {}\n\
                 in-handle rows: {relist:#?}\n\
                 fresh re-open uids: {reopened_uids:?}  (row present here => DURABLE mis-write; absent => TRANSIENT read)\n\
                 server db dir: [{}]\nlocal db dir: [{}]\n\
                 indexer(callee->server) output:\n{}\n\
                 indexer(caller->local) output:\n{}",
                remotefn.repo_uid,
                ls(&db_server),
                ls(&db_local),
                server_index_output,
                local_index_output,
            );
        }
        uids
    };

    let server = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);
    let _local_guard = helpers::server_guard::ServerGuard::start(&db_local);

    let mut local = connect_local(&db_local).await;

    // Detailed (non-concise) format: auto-detection needs the repo_uid +
    // canonical_id annotations that concise traces omit.
    let params = json!({
        "symbol": "entryfn",
        "max_depth": 5,
        "response_format": "detailed",
    });

    // Direct check that auto-detection fires on the raw local trace: the stub
    // leaf must be flagged as a boundary against the local repo set.
    let ft_args = serde_json::to_string(&params).unwrap();
    let ft_resp = local
        .inner_mut()
        .flow_trace(JsonRequest { args_json: ft_args })
        .await
        .expect("local flow_trace RPC")
        .into_inner();
    let ft: Value = serde_json::from_str(&ft_resp.result_json).expect("flow_trace JSON");
    let detected = detect_boundaries_in_trace(&ft, &local_repo_uids);
    assert!(
        !detected.is_empty(),
        "detect_boundaries_in_trace must auto-detect >= 1 cross-repo boundary; got trace {ft}"
    );
    assert!(
        detected.iter().any(|b| b.name == "remotefn"),
        "the auto-detected boundary should be the remotefn stub; got {detected:?}"
    );

    let upstream = merge_upstream(server.grpc_addr(), HYBRID_TOKEN);
    let mut hybrid = HybridClient::from_parts(local, vec![upstream]);

    // EMPTY explicit boundaries — stitching must auto-detect the boundary
    // itself (explicit boundaries would skip detect_boundaries_in_trace).
    let stitched = flow_trace_with_stitching(&mut hybrid, &params, &[])
        .await
        .expect("flow_trace_with_stitching");

    let serialized = stitched.to_string();
    assert!(
        serialized.contains("server:server"),
        "stitched trace must contain server-sourced nodes (source = \"server:server\"), \
         proving the auto-detected boundary triggered a FlowTraceContinue; got {stitched}"
    );
    // remotehelper exists ONLY in the server's index: its presence proves the
    // server resolved the boundary canonical_id and walked the callee repo's
    // real call graph (remotefn -> remotehelper), not just echoed the stub.
    assert!(
        serialized.contains("remotehelper"),
        "server continuation must traverse remotefn -> remotehelper in the callee repo \
         (remotehelper is unknown to the local index); got {stitched}"
    );

    let sources = meta_sources(&stitched);
    assert!(
        sources.iter().any(|s| s == "local") && sources.iter().any(|s| s == "server"),
        "stitched flow_trace must report both 'local' and 'server' sources (the 'server' \
         entry appears when a boundary was detected and a healthy upstream was consulted; \
         the server:server assertion above is what proves the continuation); got {sources:?}"
    );
}

#[tokio::test]
async fn server_backup_rpc_produces_snapshot() {
    // The daemon performs the whole backup in-process (holds its own write lock),
    // so a single admin-authed Backup RPC yields a snapshot file on the server.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_test_repo(&repo_dir);

    // Build this RPC fixture through the library with its real write lease.
    // The shipping CLI intentionally auto-starts a daemon for indexing, which
    // would retain this private database's pidfile before ServerGuard owns it.
    nestweaver_engine::index::index_directory(
        &repo_dir,
        &db_path,
        "test",
        "file:///backup-rpc-fixture",
        "sha",
    )
    .expect("index private backup fixture");

    // Backup is admin-gated; use distinct >=32-byte tokens (startup rejects
    // short or equal tokens) and authenticate as admin.
    let admin = "admin-token-aaaaaaaaaaaaaaaaaaaaaaaa";
    let query = "query-token-bbbbbbbbbbbbbbbbbbbbbbbb";
    let guard =
        helpers::server_guard::ServerGuard::start_with_admin_and_auth(&db_path, query, admin);
    let channel = tonic::transport::Channel::from_shared(guard.grpc_addr())
        .unwrap()
        .connect()
        .await
        .expect("connect to daemon gRPC");
    let mut client = NestWeaverDaemonClient::new(channel);

    // A relative destination would resolve in the daemon's working
    // directory, not the caller's: refused, nothing written.
    let mut relative = tonic::Request::new(BackupRequest {
        output_path: "snap-relative.nwsnap.zst".to_string(),
        include_clones: false,
        overwrite: false,
    });
    relative
        .metadata_mut()
        .insert("authorization", format!("Bearer {admin}").parse().unwrap());
    let refused = client
        .backup(relative)
        .await
        .expect_err("a relative output_path must be refused");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused:?}");
    assert!(
        refused.message().contains("must be absolute"),
        "{refused:?}"
    );

    let out = dir.path().join("snap.nwsnap.zst");
    let mut req = tonic::Request::new(BackupRequest {
        output_path: out.to_string_lossy().into_owned(),
        include_clones: false,
        overwrite: false,
    });
    req.metadata_mut()
        .insert("authorization", format!("Bearer {admin}").parse().unwrap());

    let resp = client
        .backup(req)
        .await
        .expect("Backup RPC failed")
        .into_inner();

    assert!(out.exists(), "daemon wrote the snapshot to output_path");
    assert_eq!(resp.output_path, out.to_string_lossy());
    assert_eq!(resp.tier, "standard");
}

// ── nw-017 Phase B: daemon-side federation at the /mcp boundary ───────────────

/// Write a minimal valid `instance.toml` with a single `[[upstream]]` block
/// pointing at `upstream_grpc_addr`. Mirrors the engine's `MINIMAL_TOML` fixture
/// (required `snapshot_storage`/`workspace`/`inference`/`git`/`repos` sections)
/// with `repos = []` so the fronting daemon indexes nothing of its own — its DB
/// is pre-built by `index_repo`.
fn write_upstream_config(
    path: &std::path::Path,
    upstream_name: &str,
    upstream_grpc_addr: &str,
    token: &str,
) {
    // Root-level scalar keys (`instance_id`, `repos`) MUST precede every table
    // header — in TOML any bare key after a `[table]` belongs to that table.
    let toml = format!(
        r#"
instance_id = "fronting-daemon"
repos = []

[snapshot_storage]
backend = "local"
path = "/tmp/nw-fed-snapshots"

[workspace]
backend = "local"
path = "/tmp/nw-fed-workspace"

[inference]
endpoint = "http://localhost:8080"
embedding_model = "text-embedding-3-small"
summary_model = "gpt-4o-mini"

[git]
credential_method = "ssh"

[[upstream]]
name = "{upstream_name}"
url = "{upstream_grpc_addr}"
token = "{token}"
mode = "merge"
# Generous timeout: the config default (1s) is too tight for a loaded CI
# runner — one slow upstream response ejects the source and the merge
# degrades to local-only, flaking the hybrid assertions below.
timeout = "15s"
"#
    );
    std::fs::write(path, toml).expect("write instance.toml");
}

/// nw-557 F1: `brain_impact` is TwoTier-routed, so behind a daemon with a
/// healthy upstream a miss is nested as `local_impact.status`. A symbol NEITHER
/// tier knows must still be `isError: true` with the not-found envelope at the
/// top; one only the upstream knows is found, so `isError: false`.
#[tokio::test]
async fn daemon_mcp_boundary_two_tier_impact_miss_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[("server/main.js", "function serverimpactfn(x) { return x; }")],
    );
    index_repo(&server_repo, &db_server);
    let upstream = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);

    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[("local/main.js", "function localimpactfn(x) { return x; }")],
    );
    index_repo(&local_repo, &db_local);
    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "orgserver", &upstream.grpc_addr(), HYBRID_TOKEN);
    let fronting = helpers::server_guard::ServerGuard::start_with_config(&db_local, &cfg_path);
    let mcp_addr = fronting.mcp_addr();

    let client = reqwest::Client::new();
    let call = |symbol: &'static str| {
        let client = client.clone();
        let url = format!("{mcp_addr}/mcp");
        async move {
            let body: Value = client
                .post(url)
                .json(&json!({
                    "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                    "params": { "name": "brain_impact", "arguments": { "symbol": symbol } }
                }))
                .send()
                .await
                .expect("MCP HTTP tools/call request failed")
                .json()
                .await
                .unwrap();
            body
        }
    };

    // Found-on-upstream FIRST, on a cold upstream whose adaptive timeout is
    // still the full ceiling (as in `daemon_mcp_boundary_federates_two_tier`).
    // A fast first call would train a short EWMA timeout the second call can
    // exceed under parallel test load.
    let upstream_only = call("serverimpactfn").await;
    let structured = &upstream_only["result"]["structuredContent"];
    assert_eq!(structured["tier"], "two_tier", "{upstream_only}");
    assert!(
        structured["org_wide_impact"].get("results").is_some(),
        "the upstream must have answered: {upstream_only}"
    );
    assert_eq!(
        upstream_only["result"]["isError"], false,
        "found on the upstream tier is not a miss: {upstream_only}"
    );

    // A symbol neither tier knows. Whether the upstream answers `not_found`
    // or times out (`unavailable`), both tiers missed: the call is a miss.
    let miss = call("nosuchimpactsymqq").await;
    let structured = &miss["result"]["structuredContent"];
    assert_eq!(
        structured["tier"], "two_tier",
        "must be the hybrid path: {miss}"
    );
    assert_eq!(miss["result"]["isError"], true, "{miss}");
    assert_eq!(structured["status"], "not_found", "{miss}");
    assert_eq!(structured["error"], "not found", "{miss}");
    assert!(structured["message"].is_string(), "{miss}");
}

/// The daemon IS the federated coordinator at its `/mcp` boundary (ADR
/// Decision 2): a raw MCP client POSTing a two-tier-routed tool to a daemon
/// configured with an `[[upstream]]` gets a `{ local_impact, org_wide_impact }`
/// envelope plus federated provenance — no client-side `HybridClient` involved.
#[tokio::test]
async fn daemon_mcp_boundary_federates_two_tier() {
    let dir = tempfile::tempdir().unwrap();

    // Upstream ("org") server: indexes a repo whose symbol lives under server/.
    let server_repo = dir.path().join("repo_a");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[("server/main.js", "function serverimpactfn(x) { return x; }")],
    );
    index_repo(&server_repo, &db_server);
    let upstream = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);

    // Fronting daemon: indexes a DISTINCT local repo, then serves it with an
    // instance.toml that points its federation coordinator at the upstream.
    let local_repo = dir.path().join("repo_b");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[("local/main.js", "function localimpactfn(x) { return x; }")],
    );
    index_repo(&local_repo, &db_local);

    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "orgserver", &upstream.grpc_addr(), HYBRID_TOKEN);

    let fronting = helpers::server_guard::ServerGuard::start_with_config(&db_local, &cfg_path);
    let mcp_addr = fronting.mcp_addr();

    // Raw MCP client → fronting daemon /mcp. blast_radius is TwoTier-routed.
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {
                "name": "blast_radius",
                "arguments": {
                    "changed_files": ["local/main.js", "server/main.js"],
                    "max_depth": 3
                }
            }
        }))
        .send()
        .await
        .expect("MCP HTTP tools/call request failed");

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["id"], 42);
    assert_eq!(body["result"]["isError"], false, "got: {body}");

    // The tool value is the two-tier envelope the coordinator assembled.
    let structured = &body["result"]["structuredContent"];
    assert_eq!(
        structured["tier"], "two_tier",
        "daemon /mcp boundary must federate blast_radius into a two-tier envelope; got {structured}"
    );
    assert!(
        structured["local_impact"].is_object(),
        "local_impact tier must be populated; got {structured}"
    );
    assert!(
        structured["local_impact"]
            .to_string()
            .contains("localimpactfn"),
        "local_impact should reference the local symbol; got {}",
        structured["local_impact"]
    );
    assert_eq!(
        structured["org_wide_impact"]["source_server"], "orgserver",
        "org_wide_impact must be attributed to the configured upstream; got {}",
        structured["org_wide_impact"]
    );
    assert!(
        structured["org_wide_impact"].get("results").is_some(),
        "org_wide_impact must carry real server results (not the unavailable \
         fallback) — the upstream was reached; got {}",
        structured["org_wide_impact"]
    );
    assert!(
        structured["org_wide_impact"]
            .to_string()
            .contains("serverimpactfn"),
        "org_wide_impact should reference the server-only symbol; got {}",
        structured["org_wide_impact"]
    );

    // In-band provenance: federated scope, both daemon + upstream sourced.
    //
    // nw-315: on the PAYLOAD under bare keys, not on the outer envelope under
    // `nestweaver.io/*`. The namespaced spelling was a third spelling of the
    // same three facts — the CLI has always emitted `scope`/`sources`/
    // `stale_repos` on the payload and `SERVER_INSTRUCTIONS` promises that one
    // — and having three is why nobody noticed the stdio route had none.
    let meta = &body["result"]["structuredContent"]["_meta"];
    assert_eq!(
        meta["sources"],
        json!(["daemon", "orgserver"]),
        "federated result must list daemon + upstream as sources; got {meta}"
    );
    assert_eq!(
        meta["scope"], "federated",
        "federated result must stamp scope=federated; got {meta}"
    );
    assert!(
        meta["stale_repos"].is_array(),
        "stale_repos must be present as an array; got {meta}"
    );
}

// ── nw-451: CLI text rendering of the org-wide `impact` tier ──────────────
//
// `render_impact_tier_text` (main.rs:3030) and `brain_impact_org_tier`
// (main.rs:3104) were unit-tested only at the JSON-shape level
// (`brain_impact_tier_tests`, its `two_tier()` fixture) -- nothing drove the
// actual CLI binary's TEXT stdout through a real two-tier setup. The two
// tests below close that gap.
//
// SCOPE. These tests claim rendering only, not daemon-side federation
// coordination. `brain_impact` is TwoTier-routed
// (`nestweaver-federation/src/routing.rs`), and for the CLI that means the
// running `nestweaver` PROCESS's own `HybridClient::query`
// (`crates/nestweaver-client/src/hybrid.rs`) delegates to
// `nestweaver_federation::two_tier::two_tier_query`, which discovers
// `[[upstream]]` entries straight out of `--config` and dials the upstream
// itself. The autostarted LOCAL daemon never acts as a federation
// coordinator here -- that path (a raw MCP POST to a *fronting* daemon
// configured with an upstream) is what `daemon_mcp_boundary_federates_two_tier`
// above already proves. The envelope these two tests observe is assembled by
// the CLI binary's own client-side two-tier merge; the CLI may build it
// itself, and that is exactly the thing being pinned.

/// Bind a TCP port and immediately release it, returning a port number that
/// nothing is listening on. Used as a "genuinely unreachable" upstream
/// address -- a bound-then-closed port refuses the connection immediately,
/// unlike an unroutable IP (which can hang) or a made-up hostname (which can
/// resolve unpredictably in some CI DNS setups).
///
/// Bind-then-release is inherently racy -- another process on the same host
/// could rebind this exact port before the CLI dials it. A held listener
/// would close that race, but then the address would refuse the connection
/// for the WRONG reason (a live listener not accepting) rather than the one
/// this test wants (nothing there at all); the window between release and
/// dial is microseconds, so the trade is accepted rather than engineered
/// around.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Point every HOME/XDG variable a spawned `nestweaver` process consults at
/// scratch directories under `home`, strip anything that could smuggle a
/// bypass request into the child, and shorten the autostarted daemon's
/// ephemeral idle window so it does not linger for the production default
/// (60s) after the test moves on.
///
/// Isolating `XDG_CONFIG_HOME`/`HOME` is load-bearing, not cosmetic: the
/// CLI's upstream discovery
/// (`nestweaver_federation::discovery::discover_upstreams_with_config`) also
/// reads `$XDG_CONFIG_HOME/nestweaver/upstreams.toml` and honors
/// `NESTWEAVER_UPSTREAM` -- either one, left un-isolated, could silently add
/// to or shadow the single upstream these tests configure via `--config`.
/// `XDG_RUNTIME_DIR`/`XDG_STATE_HOME` are isolated for the same reason on the
/// daemon side: the autostarted daemon's socket (runtime dir) and
/// pidfile/state live under these, and an un-isolated pair would have the
/// test's autostarted daemon compete for the SAME socket/pidfile paths a
/// developer's real daemon (or another parallel test) uses. The
/// `NESTWEAVER_NO_DAEMON`/`NESTWEAVER_ALLOW_NO_DAEMON` removals follow the
/// same `env_remove` idiom `daemon_test.rs`'s `daemon_cmd()` uses to
/// guarantee the daemon-routed path is exercised regardless of the
/// surrounding shell's environment.
fn isolate_nestweaver_env(cmd: &mut StdCommand, home: &std::path::Path) {
    cmd.env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_UPSTREAM")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "5");
}

/// Best-effort immediate shutdown of the daemon these tests autostart against
/// `db_path`, so it does not sit around for its (shortened) idle window after
/// the test's tempdir is gone. Errors are ignored: cleanup, not an assertion.
fn stop_daemon_quietly(db_path: &std::path::Path, home: &std::path::Path) {
    let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    cmd.args(["daemon", "--db", &db_path.display().to_string(), "stop"]);
    // Pin daemon routing explicitly, visibly to `every_cli_invocation_pins_its_daemon_routing`
    // (tests/cli_test.rs ~4908): that guard scans the literal source text
    // following each `CARGO_BIN_EXE_nestweaver` constructor for
    // `NESTWEAVER_NO_DAEMON`, so a pin buried inside `isolate_nestweaver_env`'s
    // OWN body (a different function) is invisible to it. `isolate_nestweaver_env`
    // still removes it too, redundantly but harmlessly.
    cmd.env_remove("NESTWEAVER_NO_DAEMON");
    isolate_nestweaver_env(&mut cmd, home);
    let _ = cmd.output();
}

/// RAII cleanup for the daemon these tests autostart against `db`. Runs the
/// same best-effort `daemon ... stop` as [`stop_daemon_quietly`] on `Drop`,
/// so the daemon is reaped even when an assertion panics mid-test -- the
/// trailing statement it replaces would never run in that case. Mirrors
/// `ServerGuard`'s own kill-on-drop convention
/// (`tests/helpers/server_guard.rs:26-29`, "the child is killed... ensuring
/// cleanup even on test panics").
///
/// `isolate_nestweaver_env`'s `NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS=5`
/// remains a backstop for the case this guard's own `Drop` never runs (a hard
/// process abort) -- it is not the primary cleanup mechanism once this guard
/// exists.
struct AutostartedDaemonGuard {
    db: std::path::PathBuf,
    home: std::path::PathBuf,
}

impl AutostartedDaemonGuard {
    /// Construct BEFORE the CLI invocation that autostarts the daemon (or
    /// immediately after), so the guard is live for the whole call and any
    /// assertion that follows it -- not just for a successful return.
    fn new(db: &std::path::Path, home: &std::path::Path) -> Self {
        Self {
            db: db.to_path_buf(),
            home: home.to_path_buf(),
        }
    }
}

impl Drop for AutostartedDaemonGuard {
    fn drop(&mut self) {
        // Best-effort and infallible by construction: `stop_daemon_quietly`
        // already discards its `Output`/spawn error, and `Drop` must never
        // panic (a panic during unwind would abort the process).
        stop_daemon_quietly(&self.db, &self.home);
    }
}

/// Drive the real `nestweaver` binary's `impact` text output through a
/// healthy two-tier setup: a local daemon (autostarted by the CLI itself,
/// pointed at `--config` for upstream discovery) and a real upstream
/// `ServerGuard`. Per the gate at main.rs ~20156
/// (`use_daemon && repo_filter.is_none() && min_score.is_none() && confidence
/// <= 0.0`), the invocation deliberately passes none of `--repo`,
/// `--min-score`, `--confidence`, and never sets `NESTWEAVER_NO_DAEMON` --
/// any one of those would fall through to the direct (non-daemon,
/// non-federated) path and this test would prove nothing about the org-wide
/// renderer.
#[tokio::test]
async fn daemon_impact_cli_renders_org_wide_tier_text() {
    let dir = tempfile::tempdir().unwrap();

    // Upstream ("org") server: carries the SAME symbol name the CLI queries
    // (`two_tier_query` forwards `params` upstream unchanged), with a real
    // dependent so the org-wide `impact_nodes` list is non-empty -- the
    // dependent's name in stdout is what proves the tier actually rendered,
    // not merely its heading.
    let server_repo = dir.path().join("repo_upstream");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &server_repo,
        &[(
            "server/main.js",
            "function localimpactfn(x) { return x; }\n\
             function orgwidedependentfn(x) { return localimpactfn(x); }",
        )],
    );
    index_repo(&server_repo, &db_server);
    let upstream = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);

    // Local db: must ALSO resolve `localimpactfn`, or the daemon route's
    // not-found branch (main.rs ~20196) returns before the org tier is ever
    // read.
    let local_repo = dir.path().join("repo_local");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[("local/main.js", "function localimpactfn(x) { return x; }")],
    );
    index_repo(&local_repo, &db_local);

    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "orgserver", &upstream.grpc_addr(), HYBRID_TOKEN);

    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    // Constructed BEFORE the CLI invocation so the daemon it autostarts is
    // reaped on drop even if an assertion below panics.
    let _daemon_guard = AutostartedDaemonGuard::new(&db_local, &home);

    let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    cmd.args([
        "impact",
        "localimpactfn",
        "--db",
        &db_local.display().to_string(),
        "--config",
        &cfg_path.display().to_string(),
    ]);
    // Pin daemon routing explicitly, visibly to `every_cli_invocation_pins_its_daemon_routing`
    // (tests/cli_test.rs ~4908): that guard scans the literal source text
    // following each `CARGO_BIN_EXE_nestweaver` constructor for
    // `NESTWEAVER_NO_DAEMON`, so a pin buried inside `isolate_nestweaver_env`'s
    // OWN body (a different function) is invisible to it. `isolate_nestweaver_env`
    // still removes it too, redundantly but harmlessly.
    cmd.env_remove("NESTWEAVER_NO_DAEMON");
    isolate_nestweaver_env(&mut cmd, &home);
    let output = cmd.output().expect("failed to run nestweaver impact");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "impact should succeed with a healthy upstream; stdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Org-wide impact (via "),
        "must render the org-wide tier heading; got stdout={stdout}"
    );
    assert!(
        stdout.contains("orgwidedependentfn"),
        "the org tier's own impact node must be rendered, not just its \
         heading; got stdout={stdout}"
    );
}

/// COUNTERWEIGHT to the test above: an upstream that is healthy at discovery
/// time (`UpstreamHandle::healthy` starts `true`,
/// `nestweaver-federation/src/upstream.rs`, and its gRPC channel connects
/// lazily) but refuses the actual dispatch -- a bound-then-released port,
/// nothing listening -- must still render as `two_tier`, with `org_wide_impact`
/// reported as unavailable rather than silently dropped
/// (`nestweaver_federation::two_tier::two_tier_query`'s `server_result ==
/// None` branch). This is the same branch
/// `an_unavailable_upstream_is_an_org_tier_without_results` already proves at
/// the JSON level (main.rs `brain_impact_tier_tests`); this test proves the
/// CLI's TEXT renderer reaches it end to end, and that the local tier still
/// renders unaffected alongside it.
#[tokio::test]
async fn daemon_impact_cli_renders_org_wide_tier_unavailable() {
    let dir = tempfile::tempdir().unwrap();

    let dead_port = free_port();
    let dead_upstream_addr = format!("http://127.0.0.1:{dead_port}");

    let local_repo = dir.path().join("repo_local");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &local_repo,
        &[(
            "local/main.js",
            "function localimpactfn(x) { return x; }\n\
             function localdependentfn(x) { return localimpactfn(x); }",
        )],
    );
    index_repo(&local_repo, &db_local);

    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "deadorg", &dead_upstream_addr, HYBRID_TOKEN);

    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    // Constructed BEFORE the CLI invocation so the daemon it autostarts is
    // reaped on drop even if an assertion below panics.
    let _daemon_guard = AutostartedDaemonGuard::new(&db_local, &home);

    let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
    cmd.args([
        "impact",
        "localimpactfn",
        "--db",
        &db_local.display().to_string(),
        "--config",
        &cfg_path.display().to_string(),
    ]);
    // Pin daemon routing explicitly, visibly to `every_cli_invocation_pins_its_daemon_routing`
    // (tests/cli_test.rs ~4908): that guard scans the literal source text
    // following each `CARGO_BIN_EXE_nestweaver` constructor for
    // `NESTWEAVER_NO_DAEMON`, so a pin buried inside `isolate_nestweaver_env`'s
    // OWN body (a different function) is invisible to it. `isolate_nestweaver_env`
    // still removes it too, redundantly but harmlessly.
    cmd.env_remove("NESTWEAVER_NO_DAEMON");
    isolate_nestweaver_env(&mut cmd, &home);
    let output = cmd.output().expect("failed to run nestweaver impact");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "impact should still succeed with an unreachable upstream (local tier \
         found, org tier reported unavailable); stdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Org-wide impact: unavailable"),
        "an upstream that refuses the connection must render the \
         'unavailable' branch, not silently drop the org section; got \
         stdout={stdout}"
    );
    assert!(
        !stdout.contains("Org-wide impact (via "),
        "the healthy-tier heading must not also appear for a dead upstream; \
         got stdout={stdout}"
    );

    // The local tier must still render, unaffected by the org tier's
    // failure -- guards against a regression that renders the org section
    // but silently drops the local one.
    assert!(
        stdout.contains("localdependentfn"),
        "local tier must still render its own dependent; got stdout={stdout}"
    );
}

/// A repository-restricted HTTP caller must never inherit the broader
/// configured upstream credential. The admin request proves the upstream
/// fixture can return its hidden canary; the restricted request must keep only
/// its already-authorized local tier and a generic, count-free withheld status.
#[tokio::test]
async fn daemon_mcp_boundary_withholds_two_tier_for_repo_restricted_caller() {
    let dir = tempfile::tempdir().unwrap();

    let hidden_repo = dir.path().join("hidden_upstream_repo");
    let db_server = dir.path().join("server").join("server.lbug");
    write_repo_files(
        &hidden_repo,
        &[
            (
                "shared/entry.js",
                "export function hiddenfederationcanary() { return 1; }",
            ),
            (
                "hidden/secret-derived-path.js",
                r#"
import { hiddenfederationcanary } from "../shared/entry.js";
export function hiddenfederationcaller() { return hiddenfederationcanary(); }
"#,
            ),
        ],
    );
    index_repo(&hidden_repo, &db_server);
    let upstream = helpers::server_guard::ServerGuard::start_with_auth(&db_server, HYBRID_TOKEN);

    let visible_repo = dir.path().join("visible_local_repo");
    let db_local = dir.path().join("local").join("local.lbug");
    write_repo_files(
        &visible_repo,
        &[
            (
                "shared/entry.js",
                "export function visiblefederationcanary() { return 1; }",
            ),
            (
                "tests/visible-federation.test.js",
                "export function visiblefederationtest() { return 1; }",
            ),
        ],
    );

    // Keep a second local repository in the same fronting daemon. Its symbols
    // and tests prove that repository scoping applies before each local
    // TwoTier result is counted or serialized, not only before federation.
    let hidden_local_repo = dir.path().join("hidden_local_repo");
    write_repo_files(
        &hidden_local_repo,
        &[
            (
                "hidden/local-caller.js",
                "export function hiddenlocalcaller() { return 1; }",
            ),
            (
                "hidden/secret-local-path.test.js",
                "export function hiddenlocaltest() { return 1; }",
            ),
        ],
    );
    index_repo(&hidden_local_repo, &db_local);
    index_repo(&visible_repo, &db_local);
    std::fs::write(
        hidden_local_repo.join("hidden/secret-local-path.test.js"),
        "export function hiddenlocaltest() { return 'hiddenbaserefcanary'; }",
    )
    .expect("dirty hidden local repo for base_ref scoping");
    {
        let store = nestweaver_store::GraphStore::open(&db_local).expect("open local graph");
        let target = store
            .lookup_symbols_by_name("visiblefederationcanary")
            .expect("lookup visible target")
            .remove(0);
        for caller_name in [
            "visiblefederationtest",
            "hiddenlocalcaller",
            "hiddenlocaltest",
        ] {
            let caller = store
                .lookup_symbols_by_name(caller_name)
                .unwrap_or_else(|error| panic!("lookup {caller_name}: {error}"))
                .remove(0);
            store
                .insert_edge(&nestweaver_schema::ResolvedEdge {
                    source_uid: caller.uid,
                    target_uid: target.uid.clone(),
                    edge_type: nestweaver_schema::EdgeType::Calls,
                    confidence: 0.9,
                    link_type: None,
                    evidence: vec![],
                })
                .unwrap_or_else(|error| panic!("insert {caller_name} edge: {error}"));
        }
    }

    let query_token = "restricted-query-token-0123456789abcdef";
    let admin_token = "restricted-admin-token-0123456789abcdef";
    let cfg_path = dir.path().join("instance.toml");
    write_upstream_config(&cfg_path, "broad-org", &upstream.grpc_addr(), HYBRID_TOKEN);
    let mut config = std::fs::read_to_string(&cfg_path).expect("read instance config");
    config.push_str(&format!(
        r#"

[authz.rules]
"{query_token}" = ["*visible_local_repo*"]
"#
    ));
    std::fs::write(&cfg_path, config).expect("write authz rule");

    let fronting = helpers::server_guard::ServerGuard::start_with_admin_auth_and_config(
        &db_local,
        query_token,
        admin_token,
        &cfg_path,
    );
    let client = reqwest::Client::new();
    let endpoint = format!("{}/mcp", fronting.mcp_addr());
    let request = |id, tool_name: &str, arguments: Value| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments
            }
        })
    };
    let blast_arguments = json!({
        "changed_files": ["shared/entry.js"],
        "max_depth": 3
    });

    // Prove the configured service credential is broad enough to expose the
    // upstream-only canary. This also warms the unrestricted local cache,
    // guarding the restricted request against cross-scope reuse.
    let admin_response = client
        .post(&endpoint)
        .bearer_auth(admin_token)
        .json(&request(61, "blast_radius", blast_arguments.clone()))
        .send()
        .await
        .expect("admin MCP request");
    assert_eq!(admin_response.status(), 200);
    let admin_body: Value = admin_response.json().await.expect("admin JSON");
    let admin_structured = &admin_body["result"]["structuredContent"];
    assert_eq!(
        admin_structured["org_wide_impact"]["source_server"], "broad-org",
        "fixture must reach the broad upstream: {admin_structured}"
    );
    assert!(
        admin_structured["org_wide_impact"]
            .to_string()
            .contains("hiddenfederationcaller"),
        "fixture must prove the upstream returns a hidden-only symbol: {admin_structured}"
    );
    assert!(
        admin_structured["org_wide_impact"]
            .to_string()
            .contains("hidden/secret-derived-path.js"),
        "fixture must prove the upstream returns a hidden-only path: {admin_structured}"
    );

    let restricted_response = client
        .post(&endpoint)
        .bearer_auth(query_token)
        .json(&request(62, "blast_radius", blast_arguments))
        .send()
        .await
        .expect("restricted MCP request");
    assert_eq!(restricted_response.status(), 200);
    let restricted_body: Value = restricted_response.json().await.expect("restricted JSON");
    assert_eq!(
        restricted_body["result"]["isError"], true,
        "restricted blast_radius must fail closed: {restricted_body}"
    );
    let refusal = restricted_body["result"]["content"][0]["text"]
        .as_str()
        .expect("restricted refusal text");
    assert!(
        refusal.contains("authorization-induced subgraph")
            && refusal.contains("refusing before seed resolution or traversal"),
        "restricted refusal must explain why traversal was not attempted: {restricted_body}"
    );

    let serialized = restricted_body.to_string();
    for hidden_marker in [
        "hidden_upstream_repo",
        "hidden/secret-derived-path.js",
        "hiddenfederationcanary",
        "hiddenfederationcaller",
        "hidden_local_repo",
        "hidden/local-caller.js",
        "hidden/secret-local-path.test.js",
        "hiddenlocalcaller",
        "hiddenlocaltest",
        "broad-org",
    ] {
        assert!(
            !serialized.contains(hidden_marker),
            "restricted response leaked hidden upstream marker {hidden_marker}: {restricted_body}"
        );
    }
    // The unrestricted local tier proves both local repositories participate
    // in impact traversal. The restricted HTTP route must refuse before local
    // traversal and before the federation envelope is assembled.
    let impact_arguments = json!({
        "symbol": "visiblefederationcanary",
        "depth": 3
    });
    let admin_impact_response = client
        .post(&endpoint)
        .bearer_auth(admin_token)
        .json(&request(63, "brain_impact", impact_arguments.clone()))
        .send()
        .await
        .expect("admin brain_impact request");
    assert_eq!(admin_impact_response.status(), 200);
    let admin_impact_body: Value = admin_impact_response
        .json()
        .await
        .expect("admin brain_impact JSON");
    assert!(
        admin_impact_body["result"]["structuredContent"]["local_impact"]
            .to_string()
            .contains("hiddenlocalcaller"),
        "fixture must prove the unrestricted local impact includes a hidden-repo caller: \
         {admin_impact_body}"
    );

    let restricted_impact_response = client
        .post(&endpoint)
        .bearer_auth(query_token)
        .json(&request(64, "brain_impact", impact_arguments))
        .send()
        .await
        .expect("restricted brain_impact request");
    assert_eq!(restricted_impact_response.status(), 200);
    let restricted_impact_body: Value = restricted_impact_response
        .json()
        .await
        .expect("restricted brain_impact JSON");
    let restricted_impact = &restricted_impact_body["result"]["structuredContent"]["local_impact"];
    assert_eq!(restricted_impact["status"], "ok");
    assert_eq!(restricted_impact["total"], 1);
    assert_eq!(restricted_impact["returned"], 1);
    assert!(
        restricted_impact
            .to_string()
            .contains("visiblefederationtest"),
        "authorized caller must remain in the local impact: {restricted_impact_body}"
    );
    assert!(
        !restricted_impact_body.to_string().contains("hiddenlocal"),
        "restricted brain_impact leaked a hidden local row or count marker: \
         {restricted_impact_body}"
    );
    assert_eq!(
        restricted_impact_body["result"]["structuredContent"]["org_wide_impact"],
        json!({
            "status": "withheld",
            "reason": "authorization-unproven"
        })
    );

    // The same boundary contract applies to affected-test selection: the
    // hidden test is present for an admin, but it cannot contribute a row,
    // path, summary count, or learned aggregate for the restricted caller.
    let tests_arguments = json!({ "changed_files": ["shared/entry.js"] });
    let admin_tests_response = client
        .post(&endpoint)
        .bearer_auth(admin_token)
        .json(&request(65, "affected_tests", tests_arguments.clone()))
        .send()
        .await
        .expect("admin affected_tests request");
    assert_eq!(admin_tests_response.status(), 200);
    let admin_tests_body: Value = admin_tests_response
        .json()
        .await
        .expect("admin affected_tests JSON");
    assert!(
        admin_tests_body["result"]["structuredContent"]["local_impact"]
            .to_string()
            .contains("hiddenlocaltest"),
        "fixture must prove the unrestricted selection includes the hidden local test: \
         {admin_tests_body}"
    );

    let restricted_tests_response = client
        .post(&endpoint)
        .bearer_auth(query_token)
        .json(&request(66, "affected_tests", tests_arguments))
        .send()
        .await
        .expect("restricted affected_tests request");
    assert_eq!(restricted_tests_response.status(), 200);
    let restricted_tests_body: Value = restricted_tests_response
        .json()
        .await
        .expect("restricted affected_tests JSON");
    let restricted_tests = &restricted_tests_body["result"]["structuredContent"]["local_impact"];
    assert_eq!(
        restricted_tests["summary"],
        "1 tier-1, 0 tier-2, 0 tier-3 tests affected"
    );
    assert!(
        restricted_tests
            .to_string()
            .contains("visiblefederationtest"),
        "authorized test must remain selected: {restricted_tests_body}"
    );
    assert!(
        !restricted_tests_body.to_string().contains("hiddenlocal"),
        "restricted affected_tests leaked a hidden local row, path, or count marker: \
         {restricted_tests_body}"
    );
    assert!(
        restricted_tests["measured"].is_null(),
        "restricted affected_tests must not expose an unscoped measured aggregate: \
         {restricted_tests_body}"
    );
    assert_eq!(
        restricted_tests_body["result"]["structuredContent"]["org_wide_impact"],
        json!({
            "status": "withheld",
            "reason": "authorization-unproven"
        })
    );

    let admin_base_ref_arguments = json!({
        "base_ref": "HEAD",
        "repo": "hidden_local_repo"
    });
    let admin_base_ref_response = client
        .post(&endpoint)
        .bearer_auth(admin_token)
        .json(&request(67, "affected_tests", admin_base_ref_arguments))
        .send()
        .await
        .expect("admin affected_tests base_ref request");
    assert_eq!(admin_base_ref_response.status(), 200);
    let admin_base_ref_body: Value = admin_base_ref_response
        .json()
        .await
        .expect("admin affected_tests base_ref JSON");
    // Tolerate transient single-node degradation: under load the upstream can
    // be momentarily ejected, dropping the two-tier envelope for this one
    // request — the fixture property (admin sees the hidden local repo) holds
    // in either envelope shape. The authz assertions below stay strict.
    let admin_base_ref_content = &admin_base_ref_body["result"]["structuredContent"];
    let admin_base_ref_changed = if admin_base_ref_content["local_impact"].is_object() {
        admin_base_ref_content["local_impact"]["changed_files"].to_string()
    } else {
        admin_base_ref_content["changed_files"].to_string()
    };
    assert!(
        admin_base_ref_changed.contains("secret-local-path.test.js"),
        "fixture must prove an explicit base_ref repo selects the hidden local repo: \
         {admin_base_ref_body}"
    );

    let restricted_base_ref_arguments = json!({ "base_ref": "HEAD" });
    let restricted_base_ref_response = client
        .post(&endpoint)
        .bearer_auth(query_token)
        .json(&request(
            68,
            "affected_tests",
            restricted_base_ref_arguments,
        ))
        .send()
        .await
        .expect("restricted affected_tests base_ref request");
    assert_eq!(restricted_base_ref_response.status(), 200);
    let restricted_base_ref_body: Value = restricted_base_ref_response
        .json()
        .await
        .expect("restricted affected_tests base_ref JSON");
    assert_eq!(
        restricted_base_ref_body["result"]["structuredContent"]["local_impact"]["changed_files"],
        json!([]),
        "restricted base_ref must diff the sole visible local repository: \
         {restricted_base_ref_body}"
    );
    assert!(
        !restricted_base_ref_body
            .to_string()
            .contains("secret-local-path.test.js"),
        "restricted base_ref leaked a changed path from the hidden local repository: \
         {restricted_base_ref_body}"
    );
}

/// A daemon with NO upstream configured is ONE node: its `/mcp` boundary must
/// keep the honest single-node stamp (`sources=["daemon"]`, `scope=single-node`)
/// AND now also carry `stale_repos` as an (empty) array — the staleness key is
/// stamped uniformly on every result, and its addition must not regress the
/// existing single-node provenance contract.
#[tokio::test]
async fn daemon_mcp_boundary_single_node_without_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let repo_dir = dir.path().join("repo");
    write_repo_files(
        &repo_dir,
        &[("local/main.js", "function solofn(x) { return x; }")],
    );
    index_repo(&repo_dir, &db_path);

    let guard = helpers::server_guard::ServerGuard::start(&db_path);
    let mcp_addr = guard.mcp_addr();

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{mcp_addr}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "blast_radius",
                "arguments": { "changed_files": ["local/main.js"], "max_depth": 3 }
            }
        }))
        .send()
        .await
        .expect("MCP HTTP tools/call request failed");

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["isError"], false, "got: {body}");

    let meta = &body["result"]["structuredContent"]["_meta"];
    assert_eq!(
        meta["sources"],
        json!(["daemon"]),
        "single-node daemon must report only itself as a source; got {meta}"
    );
    assert_eq!(
        meta["scope"], "single-node",
        "no upstream configured => scope must stay single-node; got {meta}"
    );
    assert_eq!(
        meta["stale_repos"],
        json!([]),
        "stale_repos must be an empty array when no upstream is configured; got {meta}"
    );
}

/// Exercise the public query router against two real authenticated daemons;
/// response composition must keep lookup envelopes in every configured mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hybrid_lookup_modes_preserve_rpc_shapes_and_partial_symbol_results() {
    // This case runs against the ordinary shipping binary, including locally.
    fn shipping_command(db_path: &std::path::Path) -> StdCommand {
        let mut command = StdCommand::new(env!("CARGO_BIN_EXE_nestweaver"));
        command
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .current_dir(db_path.parent().unwrap());
        command
    }
    struct BootstrapStop {
        db_path: std::path::PathBuf,
        armed: bool,
    }
    impl Drop for BootstrapStop {
        fn drop(&mut self) {
            if self.armed {
                let _ = shipping_command(&self.db_path)
                    .args(["daemon", "--db"])
                    .arg(&self.db_path)
                    .arg("stop")
                    .output();
            }
        }
    }
    fn index_and_provision_source(repo_dir: &std::path::Path, db_path: &std::path::Path) {
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let mut cleanup = BootstrapStop {
            db_path: db_path.to_path_buf(),
            armed: true,
        };
        let indexed = shipping_command(db_path)
            .args(["index", "--repo"])
            .arg(repo_dir)
            .arg("--db")
            .arg(db_path)
            .output();
        let listed = shipping_command(db_path)
            .args(["list-repos", "--json", "--db"])
            .arg(db_path)
            .output();
        // Always stop before asserting or parsing, including failed CLI calls.
        let stopped = shipping_command(db_path)
            .args(["daemon", "--db"])
            .arg(db_path)
            .arg("stop")
            .output();
        if stopped.as_ref().is_ok_and(|output| output.status.success()) {
            cleanup.armed = false;
        }
        let indexed = indexed.expect("ordinary index command must execute");
        let listed = listed.expect("ordinary repo-list command must execute");
        let stopped = stopped.expect("ordinary stop command must execute");
        assert!(indexed.status.success(), "index failed: {indexed:?}");
        assert!(listed.status.success(), "list-repos failed: {listed:?}");
        assert!(
            stopped.status.success(),
            "bootstrap stop failed: {stopped:?}"
        );
        let repos: Vec<nestweaver_schema::Repo> = serde_json::from_slice(&listed.stdout).unwrap();
        assert_eq!(repos.len(), 1, "one actual indexed fixture repo");
        let repo = &repos[0];
        assert!(!repo.url.is_empty() && !repo.indexed_sha.is_empty());
        let workspace = nestweaver_engine::bare_clone::bare_clone_root(db_path, None);
        std::fs::create_dir_all(&workspace).unwrap();
        let clone = workspace.join(format!(
            "{}.git",
            nestweaver_engine::pull::clone_dir_name_from_url(&repo.url)
        ));
        let cloned = StdCommand::new("git")
            .current_dir(db_path.parent().unwrap())
            .args(["clone", "--bare", "--"])
            .arg(repo_dir)
            .arg(&clone)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "real bare clone failed: {cloned:?}"
        );
        let commit = StdCommand::new("git")
            .current_dir(db_path.parent().unwrap())
            .arg("--git-dir")
            .arg(&clone)
            .args([
                "cat-file",
                "-e",
                &format!("{}^{{commit}}", repo.indexed_sha),
            ])
            .output()
            .unwrap();
        assert!(
            commit.status.success(),
            "clone must contain indexed commit: {commit:?}"
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let local_repo = dir.path().join("local-repo");
    let remote_repo = dir.path().join("remote-repo");
    let local_db = dir.path().join("local/db.lbug");
    let remote_db = dir.path().join("remote/db.lbug");
    write_repo_files(
        &local_repo,
        &[("main.js", "function localfn() { return 1; }")],
    );
    write_repo_files(
        &remote_repo,
        &[("main.js", "function serverfn() { return 2; }")],
    );
    index_and_provision_source(&local_repo, &local_db);
    index_and_provision_source(&remote_repo, &remote_db);
    let _local_server =
        helpers::server_guard::ServerGuard::start_with_auth_graceful(&local_db, HYBRID_TOKEN);
    let remote_server =
        helpers::server_guard::ServerGuard::start_with_auth_graceful(&remote_db, HYBRID_TOKEN);
    for mode in [
        RoutingMode::Fallback,
        RoutingMode::Merge,
        RoutingMode::Primary,
    ] {
        let config = UpstreamConfig {
            name: Some("server".into()),
            url: remote_server.grpc_addr(),
            token: Some(HYBRID_TOKEN.into()),
            mode,
            repos: vec![],
            timeout: "15s".into(),
            fallback_timeout: Some("15s".into()),
            ca_cert: None,
            vault_mappings: Default::default(),
        };
        let local = connect_local(&local_db).await;
        let mut hybrid =
            HybridClient::from_parts(local, vec![UpstreamHandle::from_config(&config).unwrap()]);
        let value = hybrid
            .query(
                "read_symbols",
                &json!({"targets":["localfn","main::serverfn"],"include_neighbors":0}),
            )
            .await
            .unwrap();
        assert!(value.get("results").is_none(), "{mode:?}: {value}");
        let symbols = value["symbols"]
            .as_array()
            .expect("top-level symbol windows");
        assert!(
            symbols.iter().any(|row| row["name"] == "serverfn"),
            "{mode:?}: {value}"
        );
        assert!(
            symbols.iter().all(|row| row["body_available"] == true
                && row["body"].as_str().is_some_and(|body| row["name"]
                    .as_str()
                    .is_some_and(|name| body.contains(name)))),
            "each hit must read genuine indexed source: {mode:?}: {value}"
        );
        if mode != RoutingMode::Primary {
            assert_eq!(symbols.len(), 2, "{mode:?}: {value}");
            assert_eq!(value["not_found"], json!([]), "{mode:?}: {value}");
        } else {
            assert_eq!(
                symbols.len(),
                1,
                "Primary must retain upstream preference: {value}"
            );
            assert_eq!(value["not_found"], json!(["localfn"]));
        }
        let found = hybrid
            .query(
                "read_symbols",
                &json!({"targets":["localfn"],"include_neighbors":0}),
            )
            .await
            .unwrap();
        if mode == RoutingMode::Fallback {
            assert_eq!(
                found["_meta"]["upstream_attempts"][0]["outcome"], "skipped",
                "{found}"
            );
            assert_eq!(found["symbols"][0]["name"], "localfn");
        }
        // The local tool reports a clean summary miss as total=returned=0,
        // without a not_found status. Both modes must still answer remotely.
        if mode != RoutingMode::Primary {
            let remote_summary = hybrid
                .query(
                    "get_summary",
                    &json!({"level":"symbol","target":"serverfn"}),
                )
                .await
                .unwrap();
            assert!(
                remote_summary["total"].as_u64().unwrap() > 0,
                "{mode:?}: {remote_summary}"
            );
            assert!(
                !remote_summary["summaries"].as_array().unwrap().is_empty(),
                "{remote_summary}"
            );
            assert_eq!(
                remote_summary["_meta"]["upstream_attempts"][0]["outcome"],
                "success"
            );
        }
        if mode == RoutingMode::Merge {
            let summary = hybrid
                .query("get_summary", &json!({"level":"symbol","target":"localfn"}))
                .await
                .unwrap();
            assert!(summary.get("summaries").is_some(), "{summary}");
            assert!(summary.get("results").is_none(), "{summary}");
            let missing = hybrid
                .query("read_symbols", &json!({"targets":["no_such_symbol_92841"]}))
                .await
                .unwrap();
            assert_eq!(missing["not_found"], json!(["no_such_symbol_92841"]));
            assert!(missing.get("results").is_none(), "{missing}");
        }
    }
    eprintln!("hybrid_lookup_modes: all original assertions passed; draining owned query servers");
}
