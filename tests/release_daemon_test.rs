//! Standard-artifact acceptance tests. Fixture setup itself uses the daemon.
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

// Each fixture verifies that every daemon present at its start remains intact.
// Another fixture's legitimate shutdown must not race with that inventory.
// Keep the entire fixture lifecycle (including Python cleanup) under this lock.
static RELEASE_FIXTURE_LOCK: Mutex<()> = Mutex::new(());

fn release_fixture_guard() -> MutexGuard<'static, ()> {
    RELEASE_FIXTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn run_fixture(extra: &[&str]) {
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/isolated_daemon.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .args(extra)
        .output()
        .expect("run daemon fixture with Python 3");
    assert!(
        result.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn release_daemon_fixture_bootstrap() {
    let _fixture_guard = release_fixture_guard();
    run_fixture(&[]);
}

// Actual forbidden requests are CI-only. Pure policy coverage runs locally.
#[cfg(not(feature = "ci-direct-tests"))]
#[test]
#[ignore = "CI-only forbidden-request probe"]
fn release_standard_artifact_cannot_bypass() {
    let _fixture_guard = release_fixture_guard();
    let runner = matches!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"))
        && std::env::var("RUNNER_TEMP").is_ok_and(|v| !v.is_empty())
        && std::env::var("RUNNER_OS").is_ok_and(|v| !v.is_empty())
        && std::env::var("GITHUB_RUN_ID").is_ok_and(|v| !v.is_empty());
    if !runner {
        panic!("CI-only rejection probe; local coverage is no_daemon_gate_tests");
    }
    run_fixture(&["--ci-policy-test"]);
}

#[test]
fn closed_stderr_preserves_semantic_cli_exits() {
    let _fixture_guard = release_fixture_guard();
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/closed_stderr.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("run closed-stderr daemon fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

// nw-826: a spent count-patterns budget exits 75 through the real CLI and
// daemon. Locally and in CI the CLI takes the standard daemon route (the
// fixture strips NESTWEAVER_* so no bypass variable is present).
#[test]
fn daemon_count_patterns_exit_75_through_real_cli_and_daemon() {
    let _fixture_guard = release_fixture_guard();
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/count_patterns_exit.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("run count-patterns exit daemon fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn run_shutdown_connections(scenario: &str) {
    let _fixture_guard = release_fixture_guard();
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/shutdown_connections.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .args(["--scenario", scenario])
        .output()
        .expect("run shutdown-connections daemon fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

// An MCP session older than the proxy's heartbeat tick must not stop `daemon
// stop` from finishing. Route: a real daemon process and a real `nestweaver
// mcp` proxy through the standard daemon route, so it runs locally and in CI.
#[test]
fn daemon_stop_is_not_held_up_by_an_older_mcp_session() {
    run_shutdown_connections("mcp-heartbeat");
}

// A client that completes the HTTP/2 preface and never reads must not keep the
// daemon alive after its work has drained. Same route as above.
#[test]
fn daemon_exits_within_the_grace_when_a_client_never_answers_the_close() {
    run_shutdown_connections("silent-client");
}

// A real TCP gRPC peer reaches the network drain, which must both bound
// a silent peer and avoid depending on its timer for a promptly closed one.
#[test]
fn daemon_tcp_grpc_shutdown_distinguishes_silent_and_closed_peers() {
    run_shutdown_connections("silent-network-client");
    run_shutdown_connections("closing-network-client");
}

// With a long connection grace, a second SIGTERM after the drain ends the wait
// for a client that never closes. Same route as above.
#[test]
fn daemon_exits_promptly_on_a_second_sigterm_while_a_client_never_answers() {
    run_shutdown_connections("silent-client-second-signal");
}

// The heartbeat's purpose is unchanged: it keeps an idle daemon alive for an
// open session, and it finds a successor daemon after a stop. Same route.
#[test]
fn mcp_heartbeat_keeps_the_daemon_alive_across_a_restart() {
    run_shutdown_connections("heartbeat-purpose");
}

#[test]
fn backing_file_admission_release_fixture() {
    let _fixture_guard = release_fixture_guard();
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/backing_file.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("run backing-file daemon fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn typed_backup_refusal_across_daemon_and_direct_routes() {
    let _fixture_guard = release_fixture_guard();
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/backup_refusal.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("run typed backup-refusal fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn live_daemon_artifacts_allow_repeated_restore_with_complete_retained_copies() {
    let _fixture_guard = release_fixture_guard();
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/backup_refusal.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .arg("--live-repeat")
        .output()
        .expect("run live repeat-restore fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn global_incomplete_debt_refuses_cli_and_mcp_without_false_empty_success() {
    let _fixture_guard = release_fixture_guard();
    use nestweaver_schema::{File, Repo, Symbol, SymbolKind, Visibility};
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let seed = directory.path().join("seed.lbug");
    let store = nestweaver_store::GraphStore::open_or_create(&seed).unwrap();
    store.ensure_data_instance_id("default").unwrap();
    let repo_a = nestweaver_schema::repo_uid("default", "https://example.test/complete-a");
    let repo_b = nestweaver_schema::repo_uid("default", "https://example.test/incomplete-b");
    for (uid, name) in [(&repo_a, "complete-a"), (&repo_b, "incomplete-b")] {
        store
            .insert_repo(&Repo {
                uid: uid.clone(),
                url: format!("https://example.test/{name}"),
                indexed_sha: "seed".into(),
                staleness_commits_behind: 0,
                instance_id: "default".into(),
                name: Some(name.into()),
                root_path: None,
            })
            .unwrap();
        nestweaver_engine::resolver_generation::record(&seed, uid).unwrap();
    }
    let file_uid = nestweaver_schema::file_uid(&repo_a, "src/complete.js");
    store
        .insert_file(&File {
            uid: file_uid.clone(),
            path: "src/complete.js".into(),
            repo_uid: repo_a.clone(),
            content_hash: "seed".into(),
        })
        .unwrap();
    store.insert_repo_file_edge(&repo_a, &file_uid).unwrap();
    let symbol = nestweaver_schema::symbol_uid(&repo_a, "src/complete.js", "completeSeed", 1);
    store
        .insert_symbol(&Symbol {
            uid: symbol.clone(),
            name: "completeSeed".into(),
            kind: SymbolKind::Function,
            repo_uid: repo_a.clone(),
            file_path: "src/complete.js".into(),
            start_line: 1,
            end_line: 1,
            signature: "export function completeSeed() {}".into(),
            summary: None,
            content_hash: "seed".into(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Public,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        })
        .unwrap();
    store.insert_file_symbol_edge(&file_uid, &symbol).unwrap();
    store
        .set_repo_publication_incomplete(&repo_b, "injected interrupted publication")
        .unwrap();
    assert!(
        !store
            .repo_index_incomplete(&store.lookup_repo(&repo_a).unwrap().unwrap())
            .unwrap()
    );
    assert!(
        store
            .repo_index_incomplete(&store.lookup_repo(&repo_b).unwrap().unwrap())
            .unwrap()
    );
    drop(store);
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/incomplete_scope.py"
        ))
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .arg("--seed-db")
        .arg(&seed)
        .arg("--repo-a")
        .arg(&repo_a)
        .arg("--repo-b")
        .arg(&repo_b)
        .arg("--symbol")
        .arg(&symbol)
        .output()
        .expect("run incomplete-scope standard-artifact fixture");
    assert!(
        result.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}
