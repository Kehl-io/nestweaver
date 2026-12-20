//! Integration tests for two bug classes fixed in the blast-radius trust batch:
//!
//! A. CLI→daemon arg-name contract tests — the CLI used to send wrong argument
//!    names to the daemon (`cluster` sent `id_or_name` instead of
//!    `cluster_id`, `bridges` sent `top` instead of `top_n`,
//!    `affected-tests --files` sent `files` instead of `changed_files`).
//!    These tests run the CLI against a LIVE daemon and assert success with
//!    non-empty, non-error output.
//!
//! B. Daemon-vs-direct output parity tests — for each command,
//!    stdout must be byte-identical between direct mode
//!    (`NESTWEAVER_NO_DAEMON=1`) and daemon mode, in both human and `--json`
//!    output, and exit codes must match across modes.
//!
//! Ordering matters: all DIRECT runs happen before the daemon is started (a
//! running daemon may hold the DB lock). All commands exercised here are
//! read-only, so the DB does not change between runs.
//!
//! Run with:
//!   cargo test --test parity_test

#[path = "helpers/status_observation.rs"]
mod status_observation;

use assert_cmd::Command;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::time::Duration;
use tempfile::TempDir;

// ─── Helpers (mirrors tests/daemon_test.rs — each tests/*.rs is its own crate,
// so the minimal helpers are duplicated here per project convention) ─────────

/// Helper: build a `Command` for the `nestweaver` binary **without** setting
/// `NESTWEAVER_NO_DAEMON`. This exercises the daemon path.
fn daemon_cmd() -> Command {
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    // nw-261: pin miette's render width so a diagnostic phrase cannot be split
    // mid-assertion by the runner's terminal geometry. A test asserting WHAT a
    // message says must not depend on HOW WIDE the terminal was. Tests that
    // exercise wrapping itself override or remove this deliberately.
    cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000");
    cmd.env_remove("NESTWEAVER_NO_DAEMON");
    cmd.env_remove("NESTWEAVER_ALLOW_NO_DAEMON");
    #[cfg(not(target_os = "macos"))]
    cmd.env("NESTWEAVER_DAEMON_FORK", "1");
    cmd
}

/// Helper: build a `Command` with `NESTWEAVER_NO_DAEMON=1` for direct-mode
/// (no daemon) execution.
fn no_daemon_cmd() -> Command {
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    // nw-261: pin miette's render width so a diagnostic phrase cannot be split
    // mid-assertion by the runner's terminal geometry. A test asserting WHAT a
    // message says must not depend on HOW WIDE the terminal was. Tests that
    // exercise wrapping itself override or remove this deliberately.
    cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000");
    cmd.env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1");
    cmd
}

/// Build a daemon subcommand with the correct arg order:
///   `nestweaver daemon --db <path> <action>`
fn daemon_action_cmd(db_path: &Path, action: &str) -> Command {
    let mut cmd = daemon_cmd();
    cmd.args(["daemon", "--db", &db_path.display().to_string(), action]);
    cmd
}

/// Start a daemon and wait until its Unix socket is accepting connections.
fn start_daemon(db_path: &Path) {
    daemon_action_cmd(db_path, "start").assert().success();

    let instance_id = nestweaver_daemon::instance_id_from_db_path(db_path);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    let readiness = wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || stop_daemon(db_path),
    );
    let Err(last_error) = readiness else {
        wait_for_vault_derivation_current(db_path);
        return;
    };

    let log_path = nestweaver_daemon::log_path(&instance_id);
    let log = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|error| format!("<could not read {}: {error}>", log_path.display()));
    panic!(
        "daemon socket {} did not accept connections within 10s (last error: {}); log:\n{}",
        socket.display(),
        last_error,
        log
    );
}

fn wait_for_daemon_readiness(
    timeout: Duration,
    retry_interval: Duration,
    mut connect: impl FnMut() -> std::io::Result<()>,
    cleanup: impl FnOnce(),
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match connect() {
            Ok(()) => return Ok(()),
            Err(error) if std::time::Instant::now() >= deadline => {
                cleanup();
                return Err(error);
            }
            Err(_) => std::thread::sleep(retry_interval),
        }
    }
}

/// Vault-note fixtures are indexed on the CI direct path, which does not stamp
/// Markdown derivation records. The background migrator creates them after
/// socket accept; derivation-gated reads (backlinks) must wait until Current.
fn wait_for_vault_derivation_current(db_path: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut last;
    loop {
        let output = run_via_daemon(db_path, &["brain", "status", "--json"]);
        last = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success()
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&last)
        {
            let vault_count = status_vault_count(&value);
            let pending = derivation_pending_count(&value);
            if status_observation::is_current(&value) && (vault_count == 0 || pending == Some(0)) {
                return;
            }
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "daemon vault derivation did not become current within 30s (last status: {last})"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn status_vault_count(value: &serde_json::Value) -> u64 {
    let named = value
        .pointer("/vault_count")
        .or_else(|| value.pointer("/result/vault_count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let listed = value
        .pointer("/vaults")
        .or_else(|| value.pointer("/result/vaults"))
        .and_then(|v| v.as_array())
        .map(|a| a.len() as u64)
        .unwrap_or(0);
    named.max(listed)
}

fn derivation_pending_count(value: &serde_json::Value) -> Option<u64> {
    fn walk(value: &serde_json::Value) -> Option<u64> {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(count) = map
                    .get("pending_or_blocked_vaults")
                    .and_then(|v| v.as_u64())
                {
                    return Some(count);
                }
                map.values().find_map(walk)
            }
            serde_json::Value::Array(items) => items.iter().find_map(walk),
            _ => None,
        }
    }
    walk(value)
}

/// Stop the daemon for a given DB path, ignoring errors (best-effort cleanup).
fn stop_daemon(db_path: &Path) {
    let _ = daemon_action_cmd(db_path, "stop").ok();
}

/// RAII guard that stops the daemon on drop — ensures cleanup even on panic.
struct DaemonGuard {
    db_path: PathBuf,
}

impl DaemonGuard {
    fn new(db_path: &Path) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        stop_daemon(&self.db_path);
    }
}

/// Resolve the path to the built `nestweaver` binary.
fn bin_path() -> PathBuf {
    assert_cmd::cargo::cargo_bin("nestweaver")
}

/// Create a git repo populated with the given `(relative_path, contents)` files.
fn write_repo_files(dir: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(dir)
        .output()
        .unwrap();
    for (relative_path, contents) in files {
        let path = dir.join(relative_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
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

/// Index a repo, creating the DB. Uses `NESTWEAVER_NO_DAEMON=1`.
fn create_db(repo_dir: &Path, db_path: &Path) {
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();
}

// ─── Fixture ─────────────────────────────────────────────────────────────────

/// Changed-file list (repo-relative) used by the `affected-tests` tests.
const CHANGED_FILES: &str = "src/a.js,lib/b.js";

struct Fixture {
    // Keeps the tempdir alive for the duration of the test.
    _dir: TempDir,
    db_path: PathBuf,
    /// The indexed repo's checkout root. `read-symbols` resolves each symbol's
    /// repo-relative `file_path` against a root, so a test that omits it reads
    /// against the test process's cwd, finds nothing, and compares two empty
    /// bodies (nw-340).
    repo_dir: PathBuf,
}

/// Create a scratch DB indexing a small JS repo with enough cross-directory
/// calls to yield at least one cluster and one bridge node.
fn setup_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("db").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    write_repo_files(
        &repo_dir,
        &[
            (
                "src/a.js",
                "import { helperB } from '../lib/b.js';\n\
                 import { helperC } from '../lib/c.js';\n\
                 export function mainA(x) { return helperB(x) + helperC(x); }\n\
                 export function utilA(y) { return helperB(y) * 2; }\n",
            ),
            (
                "lib/b.js",
                "import { helperC } from './c.js';\n\
                 export function helperB(n) { return helperC(n) + 1; }\n\
                 export function extraB(n) { return n - 1; }\n",
            ),
            (
                "lib/c.js",
                "export function helperC(n) { return n * 3; }\n\
                 export function otherC(n) { return n + 7; }\n",
            ),
            (
                "tests/a.test.js",
                "import { mainA } from '../src/a.js';\n\
                 export function testMainA() { return mainA(1); }\n",
            ),
        ],
    );
    create_db(&repo_dir, &db_path);

    Fixture {
        _dir: dir,
        db_path,
        repo_dir,
    }
}

/// A fixture that carries a real Project.
///
/// nw-218. `project-context` cannot be compared on a database that has none:
/// a NOT_FOUND on both routes is a byte-identical failure that asserts nothing,
/// which is why `parity_project_context_direct_vs_daemon` was DELETED rather
/// than kept. `setup_fixture` indexes four plain `.js` files and indexing never
/// creates a Project node.
///
/// The blocker was smaller than the tombstone implies: projects do not need
/// `materialize-projects` (which needs a live daemon). Three store writers are
/// enough, and all three are already used by fixtures elsewhere in this
/// workspace — `insert_project` in `tests/cli_test.rs` and
/// `tests/daemon_test.rs`, and both batch edge writers in
/// `crates/nestweaver-mcp/src/tools.rs`.
fn setup_project_fixture() -> Fixture {
    let fixture = setup_fixture();
    {
        let store = nestweaver_store::GraphStore::open_or_create(&fixture.db_path).unwrap();
        store
            .insert_project(&nestweaver_schema::Project {
                uid: "proj:parity:demo".to_string(),
                name: "demo".to_string(),
                summary: Some("parity fixture".to_string()),
                instance_id: "default".to_string(),
            })
            .unwrap();
        // Every indexed symbol is a member, so the project has real mass and a
        // small `--token-budget` genuinely truncates. A project whose members
        // all fit is a fixture that cannot observe truncation at all.
        let members: Vec<String> = store
            .list_all_symbols()
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.uid)
            .collect();
        assert!(
            members.len() >= 4,
            "the fixture must have symbol mass, or a budget cannot cut: {}",
            members.len()
        );
        store
            .batch_insert_project_symbol_edges("proj:parity:demo", &members, 1.0)
            .unwrap();
    }
    fixture
}

fn setup_contract_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("ContrÁct-Repo");
    let db_path = dir.path().join("db").join("contracts.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[(
            "openapi.yaml",
            "openapi: 3.0.0\ninfo:\n  title: Contract fixture\n  version: 1.0.0\npaths:\n  /widgets:\n    get:\n      operationId: listWidgets\n      responses:\n        '200':\n          description: ok\n",
        )],
    );
    create_db(&repo_dir, &db_path);
    Fixture {
        _dir: dir,
        db_path,
        repo_dir,
    }
}

/// Extends `setup_fixture()` with a two-note markdown vault: `Alpha`
/// `supersedes: [Beta]` in frontmatter (an F11 typed SUPERSEDES edge) and also
/// wikilinks `[[Beta]]` in its body (a generic WIKILINK edge).
///
/// nw-218. The memory tools (`memory lint`/`consolidate`/`related`) and
/// `backlinks` had no parity coverage at all, and every existing fixture in
/// this file is code-only — comparing two routes against an empty vault would
/// pass vacuously (both report seven empty lint categories, zero backlinks),
/// which is exactly the "red for a reason that is not the defect" trap this
/// file's own `setup_project_fixture` doc comment warns about. This gives
/// `memory_lint` a real `broken_wikilinks` entry (`[[Beta]]` resolves only
/// through a lower-tier fuzzy match, per `broken_links`' own tiering — NOT a
/// `supersession_chains` entry: `memory_lint`'s "still linked from" check
/// (`brain_memory.rs` ~301-305) deliberately excludes the superseding note's
/// OWN link to the note it supersedes, and Alpha is the only backlink to
/// Beta, so `supersession_chains` stays empty on this fixture),
/// `memory_related` a real SUPERSEDES neighbour, and `backlinks` a real
/// inbound link — content, not just presence, for both routes to agree on.
///
/// Thinly wraps `setup_fixture()` rather than forking it — the same idiom
/// `setup_project_fixture` already uses for `project-context`'s needs.
fn setup_fixture_with_vault_note() -> Fixture {
    let fixture = setup_fixture();
    let vault_dir = fixture.db_path.parent().unwrap().join("memory-vault");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(
        vault_dir.join("Alpha.md"),
        "---\nsupersedes: [Beta]\n---\n# Alpha\n\nSee [[Beta]] for details.\n",
    )
    .unwrap();
    std::fs::write(
        vault_dir.join("Beta.md"),
        "# Beta\n\nSome content about beta.\n",
    )
    .unwrap();
    no_daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db", &fixture.db_path.display().to_string()])
        .assert()
        .success();
    fixture
}

/// Extra unresolved wikilinks so `--limit 1` actually truncates a category
/// on both CLI routes (nw-485). Unique missing targets, not fuzzy matches.
fn add_unresolved_wikilink_notes(fixture: &Fixture, extra: usize) {
    let vault_dir = fixture.db_path.parent().unwrap().join("memory-vault");
    for i in 1..=extra {
        std::fs::write(
            vault_dir.join(format!("Gap{i}.md")),
            format!("# Gap{i}\n\n[[DefinitelyMissingNote{i}XYZ]]\n"),
        )
        .unwrap();
    }
    no_daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db", &fixture.db_path.display().to_string()])
        .assert()
        .success();
}

/// A two-repo fixture for `cross_repo_contracts`: `repo-a` exports
/// `sharedHandler`, `repo-b` exports an unrelated `useHandler`, and a
/// `CROSS_REPO_LINK` edge is inserted directly between the two real, indexed
/// symbols.
///
/// nw-218. Writing the edge with `insert_cross_repo_link` rather than relying
/// on `infer_cross_repo_call_edges`'s name-matching heuristic to fire is the
/// same "skip the inference, write the edge" idiom `setup_project_fixture`
/// already uses for `Project` membership: it makes the fixture's cross-repo
/// link a fact about the fixture, not a bet on a heuristic actually matching
/// these two names.
fn setup_cross_repo_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    let db_path = dir.path().join("db").join("cross-repo.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    write_repo_files(
        &repo_a,
        &[(
            "src/handler.js",
            "export function sharedHandler(x) { return x + 1; }\n",
        )],
    );
    write_repo_files(
        &repo_b,
        &[(
            "src/consumer.js",
            "export function useHandler(x) { return x * 2; }\n",
        )],
    );

    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_a.display().to_string(),
            "--name",
            "repo-a",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_b.display().to_string(),
            "--name",
            "repo-b",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    {
        let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
        let symbols = store.list_all_symbols().unwrap();
        let uid_a = symbols
            .iter()
            .find(|s| s.name == "sharedHandler")
            .unwrap_or_else(|| panic!("fixture must index sharedHandler: {symbols:?}"))
            .uid
            .clone();
        let uid_b = symbols
            .iter()
            .find(|s| s.name == "useHandler")
            .unwrap_or_else(|| panic!("fixture must index useHandler: {symbols:?}"))
            .uid
            .clone();
        store
            .insert_cross_repo_link(&uid_a, &uid_b, 0.9, "shared_import")
            .unwrap();
        // nw-486. The daemon/MCP envelope includes `contracts_implemented_by`
        // rows; the old direct `cross-repo-refs` path never called that
        // query, so a fixture without an IMPLEMENTS_CONTRACT edge could not
        // fail when one route dropped them.
        store
            .insert_contract(&nestweaver_schema::Contract {
                uid: "ctr:test:sharedHandler".to_string(),
                kind: "http".to_string(),
                verb: Some("GET".to_string()),
                path: Some("/shared".to_string()),
                operation_id: None,
                repo_uid: symbols
                    .iter()
                    .find(|s| s.name == "sharedHandler")
                    .unwrap()
                    .repo_uid
                    .clone(),
                source_path: "src/handler.js".to_string(),
                confidence: 1.0,
            })
            .unwrap();
        store
            .insert_edge(&nestweaver_schema::ResolvedEdge {
                source_uid: uid_a,
                target_uid: "ctr:test:sharedHandler".to_string(),
                edge_type: nestweaver_schema::EdgeType::ImplementsContract,
                confidence: 1.0,
                link_type: None,
                evidence: vec![],
            })
            .unwrap();
    }

    Fixture {
        _dir: dir,
        db_path,
        repo_dir: repo_a,
    }
}

// ─── Mode runners ────────────────────────────────────────────────────────────

/// Run the CLI in DIRECT mode (no daemon), returning the raw process output.
fn run_direct(db_path: &Path, args: &[&str]) -> Output {
    let mut cmd = StdCommand::new(bin_path());
    cmd.env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1");
    cmd.args(args)
        .arg("--db")
        .arg(db_path.display().to_string());
    cmd.output().expect("failed to run nestweaver (direct)")
}

/// Run a tool over MCP stdio and return its `structuredContent` payload.
///
/// **This is the third route, and until now this harness had no leg for it.**
/// `run_direct` and `run_via_daemon` compare A against B; the MCP server calls
/// `nestweaver_mcp::tools::dispatch` directly, so every response-shape decision
/// the CLI makes ABOVE that call — provenance, pre-cap counts, truncation
/// disclosure, summary lists, budget accounting — was invisible to this file by
/// construction. That is why a batch of route-parity findings survived a
/// release that spent six commits on route parity, and why a doc comment
/// further down asserts an equivalence it never tested.
///
/// Modelled on `tests/daemon_test.rs:301` (`mcp_tool_call_in_mode`); each
/// `tests/*.rs` is its own crate, so duplicating the minimal harness is this
/// file's stated convention.
fn run_via_mcp(db_path: &Path, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
    use std::io::Write as _;
    use std::process::Stdio;

    let frames = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "parity-test", "version": "1" } }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }),
    ];
    let input = frames
        .iter()
        .map(|frame| serde_json::to_string(frame).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    let mut child = StdCommand::new(bin_path())
        .args(["mcp", "--db", &db_path.display().to_string()])
        // Direct, like `run_direct`: any difference is then layer-shaped rather
        // than transport-shaped.
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn nestweaver mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("failed to read mcp output");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    let frame: serde_json::Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["id"] == serde_json::json!(2))
        .unwrap_or_else(|| panic!("{tool}: no tools/call frame in MCP stdout:\n{stdout}"));
    assert!(
        frame["result"]["isError"] != serde_json::json!(true),
        "{tool}: MCP returned an error: {}",
        frame["result"]
    );
    frame["result"]["structuredContent"].clone()
}

/// [`run_via_mcp`], but routed through an already-running daemon instead of
/// `--no-daemon`. Modelled on `tests/daemon_test.rs`'s `mcp_tool_call_in_mode`
/// (`McpMode::Daemon` arm), duplicated rather than shared per this file's own
/// stated convention (each `tests/*.rs` is its own crate).
///
/// nw-475 (Task 5.2, owner decision Q7): needed because the CLI's OWN
/// `--json` verbs (`hubs`, `bridges`, `context`, ...) decode the raw MCP
/// response into a typed struct before printing, which silently drops any
/// field that struct does not declare — including the new
/// `publication_in_progress`/`marker_age_s`/`in_flight_note_paths` keys this
/// task adds. Comparing THOSE verbs would not exercise the feature at all;
/// going through `nestweaver mcp` (this helper, and `run_via_mcp` for the
/// direct leg) reaches `dispatch_cancellable`'s raw `structuredContent`
/// directly, on both routes, which is the only place both routes actually
/// agree today. A CLI-side follow-up to carry these keys through the typed
/// reshape (or render an equivalent text-mode note) is tracked separately.
fn run_via_mcp_daemon(
    db_path: &Path,
    tool: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    use std::io::Write as _;
    use std::process::Stdio;

    let frames = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "parity-test", "version": "1" } }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }),
    ];
    let input = frames
        .iter()
        .map(|frame| serde_json::to_string(frame).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    let mut cmd = StdCommand::new(bin_path());
    cmd.args(["mcp", "--db", &db_path.display().to_string()])
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_UPSTREAM");
    #[cfg(not(target_os = "macos"))]
    cmd.env("NESTWEAVER_DAEMON_FORK", "1");
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn nestweaver mcp (daemon mode)");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let output = child
        .wait_with_output()
        .expect("failed to read mcp output (daemon mode)");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    let frame: serde_json::Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["id"] == serde_json::json!(2))
        .unwrap_or_else(|| panic!("{tool}: no tools/call frame in MCP (daemon) stdout:\n{stdout}"));
    assert!(
        frame["result"]["isError"] != serde_json::json!(true),
        "{tool}: MCP (daemon) returned an error: {}",
        frame["result"]
    );
    frame["result"]["structuredContent"].clone()
}

/// Run the CLI in DAEMON mode (daemon must already be running for `db_path`).
fn run_via_daemon(db_path: &Path, args: &[&str]) -> Output {
    let mut cmd = StdCommand::new(bin_path());
    cmd.env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON");
    #[cfg(not(target_os = "macos"))]
    cmd.env("NESTWEAVER_DAEMON_FORK", "1");
    cmd.args(args)
        .arg("--db")
        .arg(db_path.display().to_string());
    cmd.output().expect("failed to run nestweaver (daemon)")
}

// ─── Assertions ──────────────────────────────────────────────────────────────

/// Flatten a miette-rendered error to one lowercase line.
///
/// miette hard-wraps its message body and prefixes continuations with `│`, so
/// a phrase the code emits contiguously — "holds the write lease" — can reach a
/// test as "write\n  │ lease". A substring assertion against the raw bytes then
/// fails for a rendering reason while the message is exactly right, which reads
/// as a product bug and is not one.
fn flatten_miette(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .replace('\u{2502}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Contract assertion: exit 0 with non-empty, non-error stdout.
fn assert_successful_output(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}: expected exit 0, got {:?}; stderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.trim().is_empty(),
        "{context}: expected non-empty stdout"
    );
    assert!(
        !stdout.to_lowercase().contains("error"),
        "{context}: stdout looks like an error response:\n{stdout}"
    );
}

fn normalize_regex_diagnostics(stdout: &[u8], mode_label: &str) -> Vec<u8> {
    if mode_label == "json" {
        let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(stdout) else {
            return stdout.to_vec();
        };
        fn zero_timings(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(object) => {
                    if let Some(serde_json::Value::Object(timings)) = object.get_mut("timings") {
                        for key in ["planning_ms", "hydration_ms", "verification_ms", "total_ms"] {
                            if timings.contains_key(key) {
                                timings.insert(key.to_string(), serde_json::Value::from(0));
                            }
                        }
                    }
                    for child in object.values_mut() {
                        zero_timings(child);
                    }
                }
                serde_json::Value::Array(values) => {
                    for child in values {
                        zero_timings(child);
                    }
                }
                _ => {}
            }
        }
        zero_timings(&mut value);
        return serde_json::to_vec(&value).unwrap();
    }

    let Ok(mut text) = String::from_utf8(stdout.to_vec()) else {
        return stdout.to_vec();
    };
    let mut offset = 0;
    while let Some(relative_end) = text[offset..].find(" ms") {
        let end = offset + relative_end;
        let start = text[..end]
            .char_indices()
            .rev()
            .take_while(|(_, character)| character.is_ascii_digit())
            .last()
            .map_or(end, |(index, _)| index);
        if start == end {
            offset = end + 3;
            continue;
        }
        text.replace_range(start..end, "<elapsed>");
        offset = start + "<elapsed> ms".len();
    }
    for marker in ["plan ", "hydrate ", "verify "] {
        let mut offset = 0;
        while let Some(relative) = text[offset..].find(marker) {
            let start = offset + relative + marker.len();
            let end = start
                + text[start..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .map(char::len_utf8)
                    .sum::<usize>();
            if end > start {
                text.replace_range(start..end, "<elapsed>");
            }
            offset = start + "<elapsed>".len();
        }
    }
    text.into_bytes()
}

/// Parity assertion: deterministic stdout and equal exit codes across modes.
/// Regex execution timings are intentionally measured independently by each
/// route, so only those elapsed values are normalized; results and every work
/// counter remain byte-for-byte compared.
/// Both runs must have SUCCEEDED, and the daemon run must actually have used
/// the daemon.
///
/// `assert_parity` compared only exit code and stdout bytes. `main()` sends
/// every error to stderr and exits 1 with stdout untouched — on BOTH routes —
/// so any shared failure produced byte-identical empty stdout and equal codes,
/// and passed. Every parity test in this file was green if the command was
/// completely broken.
///
/// The second half is subtler. When an RPC fails, the CLI falls back to the
/// direct path and warns on STDERR ONLY, which byte-comparison never reads. So
/// a test could pass by running the direct implementation TWICE — the daemon
/// branch never executing is indistinguishable from it agreeing. That is
/// precisely the divergence class these tests exist to catch, so a silent
/// fallback has to be a failure, not a pass.
fn assert_both_ran_for_real(command: &str, mode_label: &str, direct: &Output, daemon: &Output) {
    for (route, output) in [("direct", direct), ("daemon", daemon)] {
        assert!(
            output.status.success(),
            "{command} ({mode_label}, {route}): expected success, got {:?}. Parity between \
             two FAILURES is not parity.\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let daemon_stderr = String::from_utf8_lossy(&daemon.stderr);
    assert!(
        !daemon_stderr.contains("the daemon could not serve"),
        "{command} ({mode_label}): the daemon run FELL BACK to the direct path, so this \
         compared one implementation against itself.\nstderr:\n{daemon_stderr}"
    );
}

/// Key ORDER is not a contract (RFC 8259 §4 — an object is an unordered
/// collection); key PRESENCE is. A missing `truncated` or `total` must fail
/// loudly rather than pass as "just ordering".
fn assert_same_key_sets(command: &str, direct: &Output, daemon: &Output) {
    fn key_paths(value: &serde_json::Value, prefix: &str, into: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    let path = format!("{prefix}.{key}");
                    into.push(path.clone());
                    key_paths(child, &path, into);
                }
            }
            // Index-free: array length is data, not shape, and two runs may
            // legitimately return different counts.
            serde_json::Value::Array(items) => {
                for item in items {
                    key_paths(item, &format!("{prefix}[]"), into);
                }
            }
            _ => {}
        }
    }
    let parse = |raw: &Output| -> Option<serde_json::Value> {
        serde_json::from_str(&String::from_utf8_lossy(&raw.stdout)).ok()
    };
    let (Some(direct_json), Some(daemon_json)) = (parse(direct), parse(daemon)) else {
        return;
    };
    let mut direct_keys = Vec::new();
    let mut daemon_keys = Vec::new();
    key_paths(&direct_json, "", &mut direct_keys);
    key_paths(&daemon_json, "", &mut daemon_keys);
    direct_keys.sort();
    direct_keys.dedup();
    daemon_keys.sort();
    daemon_keys.dedup();
    assert_eq!(
        direct_keys, daemon_keys,
        "{command} (json): the two routes emit DIFFERENT KEYS. Order is not a contract; \
         presence is — a field on one route only is exactly the drift these tests exist \
         to catch."
    );
}

fn assert_parity(command: &str, mode_label: &str, direct: &Output, daemon: &Output) {
    assert_both_ran_for_real(command, mode_label, direct, daemon);
    assert_eq!(
        direct.status.code(),
        daemon.status.code(),
        "{command} ({mode_label}): exit code diverged — direct={:?} daemon={:?}\n\
         direct stderr:\n{}\ndaemon stderr:\n{}",
        direct.status.code(),
        daemon.status.code(),
        String::from_utf8_lossy(&direct.stderr),
        String::from_utf8_lossy(&daemon.stderr)
    );
    let normalize_timings = matches!(command, "regex-search" | "count-patterns");
    let direct_normalized = if normalize_timings {
        normalize_regex_diagnostics(&direct.stdout, mode_label)
    } else {
        direct.stdout.clone()
    };
    let daemon_normalized = if normalize_timings {
        normalize_regex_diagnostics(&daemon.stdout, mode_label)
    } else {
        daemon.stdout.clone()
    };
    assert_eq!(
        direct_normalized,
        daemon_normalized,
        "{command} ({mode_label}): stdout diverged between direct and daemon mode\n\
         --- direct ---\n{}\n--- daemon ---\n{}",
        String::from_utf8_lossy(&direct.stdout),
        String::from_utf8_lossy(&daemon.stdout)
    );
}

/// Run one command in both output formats, direct mode FIRST (before the
/// daemon starts, since a running daemon may hold the DB lock), then daemon
/// mode, and assert byte-identical stdout + equal exit codes for both formats.
/// Like [`check_parity`], but compares the JSON output SEMANTICALLY.
///
/// Byte equality is the default because it is the stronger guarantee and
/// catches formatting drift as well as content drift. It is the wrong
/// assertion only where the two paths serialize the same data through
/// different types: the daemon route round-trips through `serde_json::Value`,
/// whose object is a BTreeMap and therefore alphabetises keys, while a direct
/// path serializing a struct keeps declaration order. JSON object key order
/// carries no meaning, so demanding it would be conforming the product to the
/// test. Field PRESENCE and VALUES are the contract, and those are compared.
fn check_parity_json_semantic(db_path: &Path, command: &str, args: &[&str]) {
    let mut json_args: Vec<&str> = args.to_vec();
    json_args.push("--json");

    let direct_human = run_direct(db_path, args);
    let direct_json = run_direct(db_path, &json_args);

    let _guard = DaemonGuard::new(db_path);
    start_daemon(db_path);

    let daemon_human = run_via_daemon(db_path, args);
    let daemon_json = run_via_daemon(db_path, &json_args);

    assert_parity(command, "human", &direct_human, &daemon_human);
    assert_both_ran_for_real(command, "json", &direct_json, &daemon_json);
    assert_same_key_sets(command, &direct_json, &daemon_json);

    let parse = |label: &str, raw: &Output| -> serde_json::Value {
        let text = String::from_utf8_lossy(&raw.stdout).into_owned();
        serde_json::from_str(&text).unwrap_or_else(|error| {
            panic!("{command} ({label}): stdout is not valid JSON: {error}\n{text}")
        })
    };
    assert_eq!(
        parse("direct", &direct_json),
        parse("daemon", &daemon_json),
        "{command} (json): parsed output diverged between direct and daemon mode\n\
         --- direct ---\n{}\n--- daemon ---\n{}",
        String::from_utf8_lossy(&direct_json.stdout),
        String::from_utf8_lossy(&daemon_json.stdout)
    );
    assert_eq!(
        direct_json.status.code(),
        daemon_json.status.code(),
        "{command} (json): exit code diverged"
    );
}

/// [`check_parity`] for commands that have no `--json` flag.
///
/// The default helper appends `--json` unconditionally; for a command that does
/// not accept it, BOTH routes fail with an identical clap usage error and the
/// byte comparison passes on two failures.
/// Both routes must REFUSE the same way.
///
/// Distinct from [`check_parity`], which requires success. A refusal is a real
/// contract too — "msgpack cannot represent the vault" must not depend on
/// whether a daemon is running — but asserting it needs care, because "both
/// failed identically" is exactly the hole that made every parity test vacuous
/// before `assert_both_ran_for_real`.
///
/// The difference is that failure is EXPECTED here and checked: both must fail,
/// with the same code, and each message must name `expected_reason`. A command
/// that failed for an unrelated reason — a typo'd flag, a missing database —
/// does not pass.
fn check_parity_of_refusal(db_path: &Path, command: &str, args: &[&str], expected_reason: &str) {
    let direct = run_direct(db_path, args);
    let _guard = DaemonGuard::new(db_path);
    start_daemon(db_path);
    let daemon = run_via_daemon(db_path, args);

    for (route, output) in [("direct", &direct), ("daemon", &daemon)] {
        assert!(
            !output.status.success(),
            "{command} ({route}): expected a REFUSAL, but it succeeded"
        );
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains(&expected_reason.to_lowercase()),
            "{command} ({route}): refused for the wrong reason — expected \
             {expected_reason:?}, got:\n{stderr}"
        );
    }
    assert_eq!(
        direct.status.code(),
        daemon.status.code(),
        "{command}: the two routes refused with DIFFERENT exit codes"
    );
}

fn check_parity_single_format(db_path: &Path, command: &str, args: &[&str]) {
    let direct = run_direct(db_path, args);
    let _guard = DaemonGuard::new(db_path);
    start_daemon(db_path);
    let daemon = run_via_daemon(db_path, args);
    assert_parity(command, "human", &direct, &daemon);
}

fn check_parity(db_path: &Path, command: &str, args: &[&str]) {
    let mut json_args: Vec<&str> = args.to_vec();
    json_args.push("--json");

    // Direct mode first — daemon not started yet.
    let direct_human = run_direct(db_path, args);
    let direct_json = run_direct(db_path, &json_args);

    let _guard = DaemonGuard::new(db_path);
    start_daemon(db_path);

    let daemon_human = run_via_daemon(db_path, args);
    let daemon_json = run_via_daemon(db_path, &json_args);

    assert_parity(command, "human", &direct_human, &daemon_human);
    assert_parity(command, "json", &direct_json, &daemon_json);
}

// ─── A. CLI→daemon arg-name contract tests ───────────────────────────────────

/// `cluster` must send `cluster_id` (not `id_or_name`) to the daemon: looking
/// up a cluster by its numeric ID through a live daemon must succeed.
#[test]
fn contract_cluster_by_numeric_id_via_daemon() {
    let fixture = setup_fixture();
    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);

    // Discover a real cluster ID from `clusters --json` on the same DB.
    let clusters = run_via_daemon(&fixture.db_path, &["clusters", "--json"]);
    assert_successful_output(&clusters, "clusters --json (setup)");
    let parsed: serde_json::Value =
        serde_json::from_slice(&clusters.stdout).expect("clusters --json must be valid JSON");
    let cluster_id = parsed["clusters"]
        .as_array()
        .and_then(|c| c.first())
        .and_then(|c| c["id"].as_u64())
        .expect("fixture must produce at least one cluster");

    let id_arg = cluster_id.to_string();
    let output = run_via_daemon(&fixture.db_path, &["cluster", &id_arg]);
    assert_successful_output(&output, "cluster <numeric-id> via daemon");
}

/// Same contract as above, but looking the cluster up by name.
#[test]
fn contract_cluster_by_name_via_daemon() {
    let fixture = setup_fixture();
    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);

    let clusters = run_via_daemon(&fixture.db_path, &["clusters", "--json"]);
    assert_successful_output(&clusters, "clusters --json (setup)");
    let parsed: serde_json::Value =
        serde_json::from_slice(&clusters.stdout).expect("clusters --json must be valid JSON");
    let name = parsed["clusters"]
        .as_array()
        .and_then(|c| c.first())
        .and_then(|c| c["name"].as_str())
        .expect("fixture must produce at least one cluster")
        .to_string();

    let output = run_via_daemon(&fixture.db_path, &["cluster", &name]);
    assert_successful_output(&output, "cluster <name> via daemon");
}

/// `bridges` must send `top_n` (not `top`) to the daemon.
#[test]
fn contract_bridges_top_via_daemon() {
    let fixture = setup_fixture();
    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);

    let output = run_via_daemon(&fixture.db_path, &["bridges", "--top", "3"]);
    assert_successful_output(&output, "bridges --top 3 via daemon");
}

/// `affected-tests --files` must send `changed_files` (not `files`) to the daemon.
#[test]
fn contract_affected_tests_files_via_daemon() {
    let fixture = setup_fixture();
    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);

    let output = run_via_daemon(
        &fixture.db_path,
        &["affected-tests", "--files", CHANGED_FILES],
    );
    assert_successful_output(&output, "affected-tests --files via daemon");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("tests/a.test.js"),
        "affected-tests should map src/a.js,lib/b.js to tests/a.test.js:\n{stdout}"
    );
}

// ─── B. Daemon-vs-direct output parity tests ─────────────────────────

#[test]
fn parity_count_patterns_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "count-patterns",
        &["count-patterns", "helper"],
    );
}

#[test]
fn parity_regex_search_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "regex-search",
        &["regex-search", "helper"],
    );
}

#[test]
fn parity_hubs_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "hubs", &["hubs", "--top", "3"]);
}

/// nw-321. `summary`'s text route through the daemon reads the tool's
/// `summaries` field, and this lane changed that field from a "\n"-joined
/// STRING to the structured list the CLI twin has always returned — because an
/// agent receiving prose it has to re-parse, while the human receives records,
/// is the finding. `src/main.rs` is Lane E's file and its reader still expects
/// the string, so it now falls through to the direct path instead.
///
/// That fall-through is a route change, and the whole point of this batch is
/// that a silent route change is a defect. So it is PINNED here rather than
/// assumed benign: the two routes must still produce identical human output and
/// identical exit codes. When Lane E lands D2-E5 (delete the `&& !json`
/// carve-out and read `summaries_text`), this test keeps holding — it asserts
/// the OUTPUT, not which route produced it.
#[test]
fn parity_summary_text_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "summary",
        &["summary", "--level", "file", "--token-budget", "0"],
    );
}

#[test]
fn parity_bridges_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "bridges", &["bridges", "--top", "3"]);
}

#[test]
fn parity_clusters_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "clusters", &["clusters"]);
}

#[test]
fn parity_affected_tests_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "affected-tests",
        &["affected-tests", "--files", CHANGED_FILES],
    );
}

/// `contracts drift` had the nw-097 divergence in its purest form: the daemon
/// branch printed the MCP envelope (totals, `clean`, `limit`, truncated
/// buckets) while the direct branch printed a BARE `DriftReport` — different
/// keys, no verdict, and no truncation at all. Human output matched, so only
/// `--json` exposed it, and this file is where that class of divergence is
/// caught. The fixture declares no specs and no route handlers, so this also
/// pins the healthy-empty case: both modes must agree that it is clean.
#[test]
fn parity_contracts_drift_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "contracts drift", &["contracts", "drift"]);
}

/// `contracts list` must use its dedicated daemon RPC, not the unrelated
/// symbol-oriented `cross_repo_contracts` tool followed by a direct DB read.
/// This covers both renderers, both repo-filter forms, and finally makes the
/// DB file unreadable after daemon startup: the already-open daemon can still
/// answer, while any direct-store fallback would fail.
#[test]
fn parity_contracts_list_uses_daemon_without_direct_store_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = setup_contract_fixture();
    let direct_human = run_direct(&fixture.db_path, &["contracts", "list"]);
    let direct_json = run_direct(&fixture.db_path, &["contracts", "list", "--json"]);
    assert_successful_output(&direct_human, "direct contracts list");
    assert_successful_output(&direct_json, "direct contracts list --json");
    let contracts: Vec<serde_json::Value> = serde_json::from_slice(&direct_json.stdout).unwrap();
    assert_eq!(contracts.len(), 1);
    let repo_uid = contracts[0]["repo_uid"].as_str().unwrap().to_string();

    let direct_name = run_direct(
        &fixture.db_path,
        &["contracts", "list", "--repo", "contráct-repo", "--json"],
    );
    let direct_uid = run_direct(
        &fixture.db_path,
        &["contracts", "list", "--repo", &repo_uid, "--json"],
    );

    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);
    let daemon_human = run_via_daemon(&fixture.db_path, &["contracts", "list"]);
    let daemon_json = run_via_daemon(&fixture.db_path, &["contracts", "list", "--json"]);
    let daemon_name = run_via_daemon(
        &fixture.db_path,
        &["contracts", "list", "--repo", "contráct-repo", "--json"],
    );
    let daemon_uid = run_via_daemon(
        &fixture.db_path,
        &["contracts", "list", "--repo", &repo_uid, "--json"],
    );

    assert_parity("contracts list", "human", &direct_human, &daemon_human);
    assert_parity("contracts list", "json", &direct_json, &daemon_json);
    assert_parity(
        "contracts list --repo non-ASCII case-folded name",
        "json",
        &direct_name,
        &daemon_name,
    );
    assert_parity(
        "contracts list --repo uid",
        "json",
        &direct_uid,
        &daemon_uid,
    );
    for output in [&daemon_human, &daemon_json, &daemon_name, &daemon_uid] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("fallback"),
            "unexpected fallback: {stderr}"
        );
        assert!(
            !stderr.contains("cross_repo_contracts"),
            "wrong daemon tool was invoked: {stderr}"
        );
    }

    let original_mode = std::fs::metadata(&fixture.db_path)
        .unwrap()
        .permissions()
        .mode();
    std::fs::set_permissions(&fixture.db_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let daemon_without_disk_access =
        run_via_daemon(&fixture.db_path, &["contracts", "list", "--json"]);
    let daemon_error_without_fallback = run_via_daemon(
        &fixture.db_path,
        &[
            "contracts",
            "list",
            "--repo",
            "definitely-unknown",
            "--json",
        ],
    );
    std::fs::set_permissions(
        &fixture.db_path,
        std::fs::Permissions::from_mode(original_mode),
    )
    .unwrap();
    assert_successful_output(
        &daemon_without_disk_access,
        "daemon contracts list with unreadable DB path",
    );
    assert_eq!(daemon_without_disk_access.stdout, direct_json.stdout);
    assert!(daemon_without_disk_access.stderr.is_empty());
    // The daemon's typed repo-filter miss is reported as not found (exit
    // 2): answered by the daemon, not retried against the store.
    assert_eq!(
        daemon_error_without_fallback.status.code(),
        Some(2),
        "{:?}",
        daemon_error_without_fallback
    );
    let error = flatten_diagnostic(&daemon_error_without_fallback.stderr);
    assert!(
        error.contains("repo filter entry \"definitely-unknown\"") && error.contains("not found"),
        "daemon error must name the unmatched repo; got: {error}"
    );
    assert!(!error.contains("cross_repo_contracts"));

    let explicit_empty = run_via_daemon(
        &fixture.db_path,
        &["contracts", "list", "--repo", "", "--json"],
    );
    // An empty selector is malformed argv: usage exit 64.
    assert_eq!(explicit_empty.status.code(), Some(64), "{explicit_empty:?}");
    let empty_error = flatten_diagnostic(&explicit_empty.stderr);
    assert!(
        empty_error.contains("repository selector cannot be empty"),
        "explicit-empty error must name the empty repo; got: {empty_error}"
    );
}

/// nw-108: `dead-code`'s daemon branch printed the RPC response verbatim with
/// no `if json` guard, so the OUTPUT FORMAT depended on whether a daemon
/// happened to be running rather than on the flag — text standalone, JSON once
/// the daemon was up. The text renderer was never missing; it was simply not
/// reached. This is the nw-097 divergence family, and the reason it survived is
/// that `dead-code` was not in this file.
/// Flatten a rendered `miette` diagnostic for substring assertions.
///
/// The renderer hard-wraps to the terminal width and prefixes continuation
/// lines with a `│` gutter, so a message the code emits as one string arrives
/// split across lines: `"no\n  │ indexed repo matches --repo 'definitely-\n  │
/// unknown'"`. Asserting on the raw bytes therefore tests the renderer's
/// current wrap width rather than the contract under test — the same assertion
/// passes or fails depending on how wide the box happens to be.
///
/// Strip the gutter and collapse all whitespace to single spaces so the
/// assertions below check what they mean to check: that the error names the
/// repo and refuses the fallback.
fn flatten_diagnostic(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace('\u{2502}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Drop the semantic-availability note before comparing direct and daemon output.
///
/// That note is a DELIBERATE difference between the two paths, not an accident:
/// the direct path passes no embedding model, so `semantic_applied` is always
/// false there and the note always prints, while the daemon prints it only when
/// its own embedding state says semantic retrieval was unavailable. nw-120 added
/// it precisely so a reader can tell which path produced a ranking.
///
/// Asserting byte-equality across that note therefore tests the daemon's
/// embedding-probe state, not renderer parity. The probe is cached and
/// time-bounded, so the assertion passed only while the fixture happened to
/// leave the daemon without semantic too — a flake confirmed on main, not
/// introduced here.
///
/// Strip the note and keep everything else strict: renderer parity is what this
/// suite is for, and the note has its own coverage below.
fn strip_semantic_note(bytes: &[u8]) -> String {
    redact_bundle_ids(bytes)
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            !line.starts_with("note: semantic retrieval ")
                && !line.starts_with("Semantic diagnostic:")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace generated bundle IDs with a fixed placeholder.
///
/// `investigate` mints a fresh `bndl_<hex>` per invocation, so its stdout is
/// never byte-identical across two runs — comparing raw bytes would test the ID
/// generator, not the renderer.
fn redact_bundle_ids(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut rest: &str = &text;
    while let Some(pos) = rest.find("bndl_") {
        out.push_str(&rest[..pos]);
        out.push_str("bndl_<redacted>");
        let after = &rest[pos + "bndl_".len()..];
        let end = after
            .find(|c: char| !c.is_ascii_hexdigit())
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// nw-108: `investigate` carried the identical defect to `dead-code` — its
/// daemon branch printed the RPC response verbatim, so the format followed
/// process state rather than the flag.
#[test]
fn parity_investigate_human_direct_vs_daemon() {
    let fixture = setup_fixture();
    let args: &[&str] = &["investigate", "alpha"];

    let direct = run_direct(&fixture.db_path, args);

    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);
    let daemon = run_via_daemon(&fixture.db_path, args);

    assert_eq!(
        direct.status.code(),
        daemon.status.code(),
        "investigate (human): exit code diverged"
    );
    assert_eq!(
        strip_semantic_note(&direct.stdout),
        strip_semantic_note(&daemon.stdout),
        "investigate (human): stdout diverged between direct and daemon mode"
    );

    // The note itself is still pinned, on the path whose behaviour is
    // deterministic: the direct path passes no embedding model, so it must
    // always disclose that the ranking was lexical.
    let direct_text = String::from_utf8_lossy(&direct.stdout);
    assert!(
        direct_text.contains("note: semantic retrieval did not contribute")
            && direct_text.contains("Semantic diagnostic:"),
        "the direct path has no embedding model and must say so; got: {direct_text}"
    );
}

///
/// Now covers `--json` too. It was scoped to human-only because the payloads
/// genuinely diverged: the daemon wrapped its result in `_meta` while the direct
/// path omitted it, and the confidence serialised as "medium" through the daemon
/// but "Medium" direct — the same field disagreeing with itself depending on
/// whether a daemon was running. Both are fixed (nw-117), so json parity is the
/// acceptance test for that fix.
#[test]
fn parity_dead_code_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "dead-code",
        &["dead-code", "--limit", "5"],
    );
}

/// nw-111 (5): `blast-radius` and `flow-trace` are the product's headline
/// capabilities and existed only as MCP tools — absent from the CLI, which is the
/// discovery surface. They are thin wrappers over the SAME
/// `nestweaver_mcp::tools::dispatch` the daemon runs, so both modes must agree.
///
/// Covered from the outset rather than added after a divergence is reported:
/// `dead-code` and `investigate` both shipped emitting JSON or text depending on
/// whether a daemon happened to be running, and survived because they were not in
/// this file (nw-108).
#[test]
fn parity_blast_radius_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "blast-radius",
        &["blast-radius", "--files", CHANGED_FILES, "--depth", "2"],
    );
}

#[test]
fn parity_flow_trace_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "flow-trace",
        &["flow-trace", "mainA", "--max-depth", "2"],
    );
}

/// `export --scope` was honoured by the direct path and silently DROPPED by
/// the daemon path: the CLI never sent `scope` and the daemon never read it.
/// Because the daemon route is the default, the flag did nothing for most
/// users while the engine-level scope tests passed. Parity is the only place
/// that catches a flag lost on the wire.
#[test]
fn parity_export_scope_direct_vs_daemon() {
    let fixture = setup_fixture();
    for scope in ["all", "code", "vault"] {
        // `export` has no `--json`, and `check_parity` appends it — so the
        // json leg failed on BOTH routes and the byte comparison passed on two
        // identical usage errors. Compare only the real output.
        check_parity_single_format(
            &fixture.db_path,
            &format!("export --scope {scope}"),
            &["export", "--format", "graphml", "--scope", scope],
        );
    }
}

/// Coverage sweep. Thirty commands route through the daemon; fourteen had a
/// parity case. Every transport divergence found in the 7.0.0 review was the
/// same shape — right on one path, wrong or absent on the other — and CI
/// caught none of them, because both paths pass their own tests. These are the
/// remaining routed commands whose fixture requirements are already met.
///
/// A command is worth covering here even when it currently agrees: the value
/// is catching the day it stops.
#[test]
fn parity_list_repos_direct_vs_daemon() {
    let fixture = setup_fixture();
    // Semantic: the direct path serializes a struct (declaration order), the
    // daemon path round-trips through `serde_json::Value` (alphabetised). Same
    // fields, same values, different key order — which is not a contract.
    check_parity_json_semantic(&fixture.db_path, "list-repos", &["list-repos"]);
}

/// This one found a real bug the moment the harness stopped passing on two
/// identical failures. `context mainA` diverged three ways between routes:
///
///   1. kind rendering — `Function` vs `[Symbol/Function]`
///   2. header — `Connected (3 symbols, …)` vs `Connected (3 of 3, …)`
///   3. RELEVANCE SCORES DIFFERED — 0.2096/0.2039/0.0208 direct versus
///      0.3117/0.3046/0.0403 via daemon
///
/// (3) was the serious one, and (1) and (2) were downstream of it: the daemon
/// route was answering with `brain_context`, the code+notes hybrid, because
/// `context` had no RPC of its own. The same query returned different rankings
/// depending on whether a daemon happened to be running. `code_context` is the
/// RPC for what this command means, and both routes now build a
/// `ContextResult` and render through one function — so this is a byte
/// comparison again, and it holds.
#[test]
fn parity_brain_context_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "context",
        // Seeds are POSITIONAL; `--seeds` is not a flag. The original spelling
        // failed clap on BOTH routes, and the byte comparison passed on two
        // identical usage errors.
        &["context", "mainA"],
    );
}

#[test]
fn parity_brain_impact_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "impact", &["impact", "mainA"]);
}

#[test]
fn parity_search_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "search", &["search", "helper"]);
}

#[test]
fn parity_read_symbols_direct_vs_daemon() {
    // nw-340: `--root` is not decoration here. Without it the DIRECT route
    // resolves `src/a.js` against the test process's cwd and the DAEMON route
    // against its own — neither is the fixture repo — so both printed a header
    // with a blank line under it and this test compared two empty bodies and
    // called it parity. It is also the reason the exit code had to become a
    // discriminator: with `EXIT_SUCCESS` on an unreadable body there was
    // nothing for the test to notice.
    let fixture = setup_fixture();
    let root = fixture.repo_dir.display().to_string();
    let args = ["read-symbols", "mainA", "--root", root.as_str()];
    check_parity(&fixture.db_path, "read-symbols", &args);

    // And the body must actually be there, on both routes. Parity alone would
    // still pass on two identical blanks.
    let direct = run_direct(&fixture.db_path, &args);
    let stdout = String::from_utf8_lossy(&direct.stdout);
    assert!(
        stdout.contains("function mainA(x) { return helperB(x) + helperC(x); }"),
        "read-symbols must emit the full function declaration and body, not just its header: {stdout:?}"
    );
    assert!(
        !stdout.contains("source unavailable"),
        "the fixture root was passed, so the body must be readable: {stdout:?}"
    );
}

/// nw-470. The `--root` row above still proves an explicit tree. The product
/// change is that OMITTING `--root` must read from each repo's recorded
/// `local_root`, even when cwd is somewhere else — otherwise both routes can
/// agree on empty bodies and look like parity.
#[test]
fn parity_read_symbols_omitted_root_reads_repo_local_root() {
    let fixture = setup_fixture();
    let elsewhere = fixture
        .db_path
        .parent()
        .expect("db lives under a temp parent")
        .join("not-the-repo");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let args = ["read-symbols", "mainA"];

    let direct = {
        let mut cmd = StdCommand::new(bin_path());
        cmd.current_dir(&elsewhere)
            .env("NESTWEAVER_NO_DAEMON", "1")
            .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
            .args(args)
            .arg("--db")
            .arg(&fixture.db_path);
        cmd.output()
            .expect("failed to run nestweaver (direct, omitted root)")
    };
    assert!(
        direct.status.success(),
        "read-symbols omitted --root (direct) failed:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let direct_out = String::from_utf8_lossy(&direct.stdout);
    assert!(
        direct_out.contains("function mainA(x) { return helperB(x) + helperC(x); }"),
        "direct route must read the full function declaration and body from repo local_root when cwd is not the repo: {direct_out:?}"
    );

    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);
    let daemon = {
        let mut cmd = StdCommand::new(bin_path());
        cmd.current_dir(&elsewhere)
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON");
        #[cfg(not(target_os = "macos"))]
        cmd.env("NESTWEAVER_DAEMON_FORK", "1");
        cmd.args(args).arg("--db").arg(&fixture.db_path);
        cmd.output()
            .expect("failed to run nestweaver (daemon, omitted root)")
    };
    assert!(
        daemon.status.success(),
        "read-symbols omitted --root (daemon) failed:\n{}",
        flatten_miette(&daemon.stderr)
    );
    assert_both_ran_for_real("read-symbols omitted --root", "human", &direct, &daemon);
    let daemon_out = String::from_utf8_lossy(&daemon.stdout);
    assert_eq!(
        direct.stdout, daemon.stdout,
        "omitted --root must be identical on both routes\n--- direct ---\n{direct_out}\n--- daemon ---\n{daemon_out}"
    );
}

#[test]
fn parity_detect_changes_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(
        &fixture.db_path,
        "detect-changes",
        &["detect-changes", "--files", CHANGED_FILES],
    );
}

/// nw-218. `parity_project_context_direct_vs_daemon` was DELETED in 8.0.0
/// because `setup_fixture` creates no Project, so both routes exited NOT_FOUND
/// and the byte comparison passed on two identical failures. `setup_project_fixture`
/// removes that blocker.
///
/// Restored as a KEY-SET comparison, not the byte comparison it used to be.
/// The two routes legitimately differ on `semantic_applied` and
/// `degraded_components` — the direct path passes `HybridSearchConfig::default()`
/// and `embed_model: None` — so a byte comparison would fail for a reason that
/// is not the defect, and "the test is red for a known-benign reason" is how a
/// suite stops being read.
///
/// nw-429 UPDATE: "the direct path passes `embed_model: None`" is no longer an
/// unconditional truth — `load_direct_semantic_model` (`src/main.rs`) now loads
/// one when the `embed` feature is compiled in AND the store holds persisted
/// vectors. This fixture's DB has neither (`setup_project_fixture` never runs
/// `embed`, and this workspace's default `cargo test` has no `embed` feature),
/// so `embedding_count() == 0` still gates it off and this test's "legitimate
/// difference" framing holds AS WRITTEN. The case where it stops holding — a
/// fixture with real vectors, run under `--features embed` — is covered
/// separately by `project_context_config_forces_direct_but_keeps_semantic_ranking`
/// below, which is the one that would have caught nw-429.
#[test]
fn parity_project_context_direct_vs_daemon() {
    let fixture = setup_project_fixture();
    let db = &fixture.db_path;
    let args = &["project-context", "demo", "--json", "--token-budget", "400"];

    let direct = run_direct(db, args);
    assert!(
        direct.status.success(),
        "project-context (direct) failed:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, args);
    assert!(
        daemon.status.success(),
        "project-context (daemon) failed:\n{}",
        flatten_miette(&daemon.stderr)
    );

    assert_both_ran_for_real("project-context", "json", &direct, &daemon);
    assert_same_key_sets("project-context", &direct, &daemon);

    // The nw-188 honesty fields the deleted test was written for. These are
    // the ones a caller acts on, so they must AGREE, not merely both exist.
    let direct_json = parse_stdout("project-context (direct)", &direct);
    let daemon_json = parse_stdout("project-context (daemon)", &daemon);
    for field in ["truncated", "more_available", "seed_tokens_charged"] {
        assert_eq!(
            direct_json[field], daemon_json[field],
            "`{field}` differs between routes for the same project and the same \
             budget, so how much was dropped depends on which transport \
             answered.\ndirect: {direct_json}\ndaemon: {daemon_json}"
        );
    }

    // Counterweight: a budget the project fits must report NOT truncated, or
    // the equality above is satisfiable by both routes hardcoding `true`.
    let roomy = &[
        "project-context",
        "demo",
        "--json",
        "--token-budget",
        "16000",
    ];
    let roomy_direct = parse_stdout("project-context (roomy)", &run_direct(db, roomy));
    assert_eq!(
        roomy_direct["truncated"],
        serde_json::json!(false),
        "a budget that fits must not report truncation: {roomy_direct}"
    );
}

/// Start a daemon bound to an explicit `--config`, so its boot config matches
/// what the SAME `--config` names on the direct route — required for
/// `materialize-projects` and for `project-context --config` to route through
/// this daemon rather than being refused as a config mismatch (`daemon_may_serve`
/// forces `--config` off an already-running, differently-configured daemon).
fn start_daemon_with_config(db_path: &Path, config_path: &Path) {
    daemon_action_cmd(db_path, "start")
        .arg("--config")
        .arg(config_path.display().to_string())
        .assert()
        .success();
    let instance_id = nestweaver_daemon::instance_id_from_db_path(db_path);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || stop_daemon(db_path),
    )
    .unwrap_or_else(|error| panic!("daemon socket did not accept connections: {error}"));
    wait_for_vault_derivation_current(db_path);
}

/// nw-429, permanent regression coverage. `daemon_may_serve` forces `--config`
/// off the daemon and onto the direct route (a deliberate security boundary —
/// see its doc comment), and until this fix the direct route never had a
/// model to rank with regardless: `semantic_applied` silently read `false` and
/// `seed_tokens_charged` `0` on exactly the invocation `~/brain/CLAUDE.md`
/// mandates pinning on every vault command (`project-context --config`).
///
/// FIXTURE ADEQUACY, the thing the prior session's attempt at this could not
/// establish: real embeddings (`embed --local`, not a stub) and a real daemon
/// reaching `Embedding: State: ready` before the routes are compared. Ignored
/// by default because both preconditions need a build this workspace's plain
/// `cargo test` does not produce — see the `Run with` line below.
///
/// Run with:
///   cargo test --release --features embed,metal --test parity_test \
///     project_context_config_forces_direct_but_keeps_semantic_ranking -- --ignored
#[cfg(feature = "embed")]
#[test]
#[ignore = "requires --release --features embed,metal and a populated local model cache"]
fn project_context_config_forces_direct_but_keeps_semantic_ranking() {
    let fixture = setup_project_fixture();
    let db = &fixture.db_path;

    // Real vectors, via the same command an operator runs.
    let embed = StdCommand::new(bin_path())
        .args(["embed", "--db", &db.display().to_string(), "--local"])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .output()
        .expect("failed to run nestweaver embed");
    assert!(
        embed.status.success(),
        "embed --local failed (is ~/Library/Caches/nestweaver/models populated?):\n{}",
        String::from_utf8_lossy(&embed.stderr)
    );

    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            "instance_id = \"nw429-regress\"\n\
             repos = []\n\
             snapshot_storage = {{ backend = \"local\", path = \"{p}\" }}\n\
             workspace = {{ backend = \"local\", path = \"{p}\" }}\n\
             inference = {{ endpoint = \"http://localhost:0\", embedding_model = \"none\", \
             summary_model = \"none\" }}\n\
             git = {{ credential_method = \"ssh\" }}\n",
            p = config_dir.path().display()
        ),
    )
    .unwrap();

    let _guard = DaemonGuard::new(db);
    start_daemon_with_config(db, &config_path);

    // Fixture adequacy: a real daemon at `ready`, not merely one whose socket
    // accepts a connection -- the model loads asynchronously AFTER the socket
    // is already serving (see `load_embedding_model`'s doc comment in
    // `server.rs`), so the socket becoming reachable is not evidence the
    // embedding backend has finished loading. Poll rather than check once.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let status = StdCommand::new(bin_path())
            .args(["daemon", "--db", &db.display().to_string(), "status"])
            .output()
            .expect("failed to run daemon status");
        let status_text = String::from_utf8_lossy(&status.stdout).to_string();
        if status_text.contains("State:") && status_text.contains("ready") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the daemon must reach Embedding: State: ready within 30s for this test to \
             mean anything:\n{status_text}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let args = &["project-context", "demo", "--json", "--token-budget", "400"];

    // Route A: daemon, no --config.
    let daemon_route = parse_stdout("project-context (daemon)", &run_via_daemon(db, args));

    // Route C: --config forces direct, WHILE THE DAEMON IS RUNNING (nw-429's
    // reported hard-fail mode) -- this is the assertion the prior session
    // could not make: a real daemon, a real model, both routes compared.
    let mut direct_args: Vec<&str> = args.to_vec();
    direct_args.push("--config");
    let config_path_str = config_path.display().to_string();
    direct_args.push(&config_path_str);
    let direct = StdCommand::new(bin_path())
        .args(&direct_args)
        .arg("--db")
        .arg(db.display().to_string())
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .output()
        .expect("failed to run nestweaver project-context --config");
    assert!(
        direct.status.success(),
        "project-context --config must succeed even with a live daemon holding the DB \
         (nw-429's 'worse than filed' manifestation was 0/36 successes here):\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let direct_route = parse_stdout("project-context (--config, forced direct)", &direct);

    assert_eq!(
        direct_route["semantic_applied"],
        serde_json::json!(true),
        "the --config route must apply semantic ranking, the same as the daemon route: {direct_route}"
    );
    assert_eq!(
        daemon_route["semantic_applied"], direct_route["semantic_applied"],
        "daemon: {daemon_route}\ndirect (--config): {direct_route}"
    );
    assert_eq!(
        daemon_route["_meta"]["answer_shaping"]["embedding_model_available"],
        direct_route["_meta"]["answer_shaping"]["embedding_model_available"],
        "nw-316 Part B: this is the field that must disagree WHEN the routes do, and agree \
         once they no longer do -- daemon: {daemon_route}\ndirect: {direct_route}"
    );
}

/// msgpack must honour `--scope` on BOTH routes.
///
/// Direct mode handled msgpack BEFORE parsing `--scope`, so `--scope vault`
/// produced a code-only file and reported success, and an INVALID scope
/// succeeded too — the parse that would have rejected it never ran. The daemon
/// route rejected vault. Two routes, two answers, for a flag that is supposed
/// to mean one thing.
#[test]
fn parity_msgpack_scope_direct_vs_daemon() {
    let fixture = setup_fixture();
    // A scope msgpack CANNOT satisfy must be refused identically, and for the
    // stated reason — not merely fail.
    check_parity_of_refusal(
        &fixture.db_path,
        "export msgpack --scope vault",
        &["export", "--format", "msgpack", "--scope", "vault"],
        "code-only",
    );
    // An INVALID scope must fail on both, not slip through whichever route
    // happens to dispatch on format first.
    //
    // nw-312 moved this refusal from the handler to the PARSER, so the reason
    // changed from `unknown export scope` (an `anyhow` chain, exit 1) to clap's
    // usage error, which enumerates the legal values and exits 64. The parity
    // is now structural rather than asserted: clap runs before either route
    // dispatches, so the two cannot disagree about what a bad `--scope` is.
    check_parity_of_refusal(
        &fixture.db_path,
        "export msgpack --scope nonsense",
        &["export", "--format", "msgpack", "--scope", "nonsense"],
        "possible values: all, code, vault",
    );
}

/// nw-244: `export`'s default scope is a CONTRACT, and only its help text
/// asserted it.
///
/// The default moved from `code` to `all` deliberately, and reverting it kept
/// the suite green — because nothing ran `export` with no `--scope` and checked
/// what came out. A help string is not the behaviour.
///
/// `graphml` is the format that honours all three scopes, so it is the one that
/// can tell them apart: under `all` the export carries vault nodes, under
/// `code` it does not.
#[test]
fn export_defaults_to_the_all_scope_not_code() {
    // A fixture with BOTH code and vault content. `setup_fixture` alone is
    // code-only, so `all` and `code` produce identical output there and the
    // test would pass under either default — the assertion at the bottom
    // catches exactly that, and it fired the first time I wrote this.
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("db").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&vault_dir).unwrap();
    write_repo_files(
        &repo_dir,
        &[("src/a.js", "export function one() { return 1; }\n")],
    );
    std::fs::write(
        vault_dir.join("note.md"),
        "# A Note\n\nSome vault content.\n",
    )
    .unwrap();
    create_db(&repo_dir, &db_path);
    no_daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db", &db_path.display().to_string()])
        .assert()
        .success();
    let fixture = Fixture {
        _dir: dir,
        db_path,
        repo_dir,
    };

    let defaulted = run_direct(&fixture.db_path, &["export", "--format", "graphml"]);
    assert!(
        defaulted.status.success(),
        "export with no --scope must succeed; stderr:\n{}",
        String::from_utf8_lossy(&defaulted.stderr)
    );
    let explicit_all = run_direct(
        &fixture.db_path,
        &["export", "--format", "graphml", "--scope", "all"],
    );
    let explicit_code = run_direct(
        &fixture.db_path,
        &["export", "--format", "graphml", "--scope", "code"],
    );

    assert_eq!(
        defaulted.stdout, explicit_all.stdout,
        "no --scope must behave exactly as `--scope all`"
    );
    // The counterweight, and the half that makes the assertion above mean
    // something: `all` and `code` must actually DIFFER on this fixture. If they
    // produced identical output the test would pass under either default and
    // prove nothing.
    assert_ne!(
        explicit_all.stdout, explicit_code.stdout,
        "the fixture cannot distinguish `all` from `code`, so this test would \
         pass under either default — it needs vault content to be meaningful"
    );
}

/// nw-244: the exit CODE is the contract, and nothing asserted it.
///
/// `stale_check_help_states_the_real_exit_contract` asserts against `--help`
/// TEXT, so it passes with the runtime logic inverted. `parity_stale_check_...`
/// below asserts the two routes AGREE, so it passes if both regress together.
/// And its own doc comment said "exits 1" — the code is 2. Reverting
/// `EXIT_NEEDS_REINDEX` to `EXIT_ERROR` kept the whole suite green.
///
/// This exercises the stale path for real: index, then advance the repo one
/// commit so HEAD differs from the indexed SHA.
#[test]
fn stale_check_exits_needs_reindex_not_generic_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("db").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[("src/a.js", "export function one() { return 1; }\n")],
    );
    create_db(&repo_dir, &db_path);

    // Advance HEAD past the indexed SHA.
    std::fs::write(
        repo_dir.join("src/b.js"),
        "export function two() { return 2; }\n",
    )
    .unwrap();
    for args in [
        vec!["add", "."],
        vec![
            "-c",
            "user.email=test@test.com",
            "-c",
            "user.name=Test",
            "commit",
            "-m",
            "second",
        ],
    ] {
        StdCommand::new("git")
            .args(&args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
    }

    let output = run_direct(&db_path, &["stale-check"]);
    let code = output.status.code();

    // 2 is EXIT_NEEDS_REINDEX; 1 is EXIT_ERROR. The distinction is the whole
    // point — a CI gate keying on "stale" must not fire on an unrelated
    // failure, and vice versa. Asserting `!= 0` would pass with them merged.
    assert_eq!(
        code,
        Some(2),
        "a stale index must exit EXIT_NEEDS_REINDEX (2), not EXIT_ERROR (1) or success; \
         stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The counterweight: a FRESH index must exit 0. Without it, a change making
/// stale-check always return 2 would pass the test above.
#[test]
fn stale_check_exits_zero_when_the_index_is_current() {
    let fixture = setup_fixture();

    let output = run_direct(&fixture.db_path, &["stale-check"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "a freshly indexed repo is not stale; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `stale-check` is a freshness gate. The fixture here is freshly indexed, so
/// this asserts only that the two routes agree — the exit-code contract itself
/// is pinned by the two tests above.
#[test]
fn parity_stale_check_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity(&fixture.db_path, "stale-check", &["stale-check"]);
}

// ─── nw-210: the daemon owns the writes, and that is TESTED ──────────────────

/// The CLI and the daemon both call `TantivyIndex::open_or_create` +
/// `reindex_from_store` on the SAME index. Tantivy enforces a single writer via
/// `INDEX_WRITER_LOCK`, and `tantivy_index.rs`'s `state.lock()` is an
/// IN-PROCESS mutex that coordinates nothing across processes — so the CLI path
/// either failed with `DirectoryLockBusy` or raced on segment writes. The plain
/// JSON sidecars (cochange, gitactivity, PageRank) had no lock at all.
///
/// The fix was not to make the two writers careful with each other. It was to
/// give the database a single owner: the daemon takes a write lease for its
/// whole lifetime, and every CLI write path takes the same lease before
/// touching the store. With a daemon running, a CLI writer cannot start.
///
/// These tests exist because "the daemon owns writes" is an architectural
/// claim, and an architectural claim with no test decays into a comment.
#[test]
fn a_cli_writer_is_refused_while_the_daemon_holds_the_lease() {
    let fixture = setup_fixture();
    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);

    // `brain reindex-search` is the sharpest case: it rebuilds the Tantivy
    // index the daemon also writes, and Tantivy's own lock would surface this
    // as DirectoryLockBusy — an internal error about a lock file, rather than
    // an answer about who owns the database.
    //
    // `run_direct` sets NESTWEAVER_NO_DAEMON, so this is the BYPASS path: the
    // one that would otherwise open the store itself. Routed normally the same
    // command reaches the daemon's ReindexSearch RPC and simply works, which is
    // the point — the daemon is not a restriction, it is the owner.
    let output = run_direct(&fixture.db_path, &["brain", "reindex-search"]);

    assert!(
        !output.status.success(),
        "a second writer must be refused while the daemon holds the lease; \
         stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = flatten_miette(&output.stderr);
    assert!(
        stderr.contains("write lease"),
        "the refusal must name the LEASE, not a Tantivy lock file or a generic \
         I/O error — the operator needs to know who owns the database:\n{stderr}"
    );
    assert!(
        stderr.contains("daemon"),
        "and it must say what to do about it:\n{stderr}"
    );
}

/// The other half. Without this, a guard that refused unconditionally — or a
/// lease that was never released when the daemon stopped — would pass the test
/// above while making the CLI permanently unusable.
#[test]
fn the_same_cli_writer_succeeds_once_the_daemon_is_gone() {
    let fixture = setup_fixture();

    {
        let _guard = DaemonGuard::new(&fixture.db_path);
        start_daemon(&fixture.db_path);
        let refused = run_direct(&fixture.db_path, &["brain", "reindex-search"]);
        assert!(
            !refused.status.success(),
            "precondition: refused with daemon"
        );
    } // DaemonGuard stops the daemon, which drops the lease.

    let output = run_direct(&fixture.db_path, &["brain", "reindex-search"]);

    assert!(
        output.status.success(),
        "the lease must be RELEASED when the daemon stops, or the CLI is \
         permanently broken after any daemon ever ran; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// nw-267: `watch` and `brain watch` must take the WRITE LEASE before running
/// a direct watcher.
///
/// Both fell back to a direct watcher after a point-in-time
/// `daemon_process_running_for_db` probe — a check of a different file,
/// followed by a writer that runs for HOURS. That is CWE-367, and it is
/// verbatim the construct `embed` removed; `embed`'s comment is still in the
/// tree calling it "CWE-367 exactly" and quoting MITRE's mitigation: *"ensure
/// that locking occurs before the check, as opposed to afterwards."*
///
/// Of five production write paths, these two were the ones that never took the
/// lease. The `.lock` PID file they write is a hint for readers, not a lock —
/// it cannot survive PID reuse and an operator's `rm` erases it.
///
/// Probed the same way as `a_cli_writer_is_refused_while_the_daemon_holds_the_lease`:
/// with the daemon holding the lease, a direct watcher must refuse rather than
/// start indexing into a store it does not own.
#[test]
fn a_direct_watcher_is_refused_while_the_daemon_holds_the_lease() {
    let fixture = setup_fixture();
    let repo_dir = fixture.db_path.parent().unwrap().join("watched-repo");
    write_repo_files(
        &repo_dir,
        &[("src/a.js", "export function one() { return 1; }\n")],
    );
    let vault_dir = fixture.db_path.parent().unwrap().join("watched-vault");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Note\n").unwrap();

    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);

    let repo_arg = repo_dir.display().to_string();
    let vault_arg = vault_dir.display().to_string();
    for (label, args) in [
        ("watch", vec!["watch", repo_arg.as_str()]),
        ("brain watch", vec!["brain", "watch", vault_arg.as_str()]),
    ] {
        let output = run_direct(&fixture.db_path, &args);

        assert!(
            !output.status.success(),
            "`{label}` must refuse to run a direct watcher while the daemon \
             holds the lease; a watcher that starts here writes into a store it \
             does not own, for hours.\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = flatten_miette(&output.stderr);
        assert!(
            stderr.contains("write lease") || stderr.contains("holds the write lock"),
            "`{label}`'s refusal must name who owns the database, not surface a \
             generic I/O error:\n{stderr}"
        );
    }
}

// ─── C. The MCP leg ──────────────────────────────────────────────────────────
//
// Routes A (CLI→daemon) and B (CLI direct) were the only two this file ever
// compared. These tests add route C (MCP over stdio) for the fields the
// bounds/disclosure pass changed, so a future refactor cannot quietly reopen
// them.

/// Every path down which a JSON key can be reached, so a missing field fails
/// as a missing field rather than as "just ordering".
fn json_key_paths(value: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, prefix: &str, into: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    let path = format!("{prefix}.{key}");
                    into.push(path.clone());
                    walk(child, &path, into);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, &format!("{prefix}[]"), into);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, "", &mut out);
    out.sort();
    out.dedup();
    out
}

fn parse_stdout(command: &str, output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{command}: expected JSON on stdout ({error})\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Round every non-integer JSON number recursively, to absorb f32→f64
/// widening noise picked up in transit on one route without masking a
/// genuine content difference.
///
/// A `confidence: f32` field (`CrossRepoRef`/`BrokenLink`) serializes as a
/// clean short decimal (`0.9`) on a route that stays in an f32 context end to
/// end, and as `0.8999999761581421` on a route that widens it to f64
/// somewhere in transit (observed on the daemon leg, which round-trips
/// through JSON-RPC) — same value, two different texts. That is
/// representation noise, not the drift `parity_memory_lint_direct_vs_daemon`
/// and `parity_cross_repo_refs_direct_vs_daemon` exist to catch, so
/// those two normalize with this before comparing.
fn round_floats(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Number(n) => {
            if let Some(f) = n.as_f64()
                && f.fract() != 0.0
                && let Some(new_n) = serde_json::Number::from_f64((f * 1e4).round() / 1e4)
            {
                *n = new_n;
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(round_floats),
        serde_json::Value::Object(map) => map.values_mut().for_each(round_floats),
        _ => {}
    }
}

/// nw-320. A capped `code_context` used to report only what it RETURNED, so
/// the count agreed with the item list by construction and a truncated answer
/// was indistinguishable from a complete one. Asserted on the MCP route
/// because that is the route with no CLI enrichment layer above it: whatever
/// the tool does not say, an agent never learns.
#[test]
fn mcp_code_context_discloses_the_pre_cap_total() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let capped = run_via_mcp(
        db,
        "code_context",
        serde_json::json!({ "seeds": ["mainA"], "limit": 1 }),
    );

    let returned = capped["connected"]
        .as_array()
        .expect("connected is an array")
        .len();
    assert_eq!(returned, 1, "the cap must bite or this test proves nothing");
    for field in ["total", "returned", "truncated", "limit"] {
        assert!(
            capped.get(field).is_some(),
            "code_context (MCP) omits `{field}` — the agent cannot tell a capped \
             answer from a complete one: {capped}"
        );
    }
    let total = capped["total"].as_u64().expect("total is a number");
    assert!(
        total > returned as u64,
        "`total` is {total} for {returned} returned rows — it is counting what SURVIVED \
         the cap: {capped}"
    );
    assert_eq!(capped["truncated"], serde_json::json!(true));
}

/// nw-299(a). `clusters` declared no bounding parameter and applied none, and
/// `additionalProperties: false` meant a caller-supplied `limit` was actively
/// REJECTED — 98.7 MB from a default call with no way for a client to prevent
/// it. The bound must be accepted, applied, and disclosed.
#[test]
fn mcp_clusters_accepts_applies_and_discloses_its_bound() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let unbounded = run_via_mcp(db, "clusters", serde_json::json!({}));
    let all = unbounded["clusters"]
        .as_array()
        .expect("clusters is an array")
        .len();
    assert_eq!(
        unbounded["total"].as_u64().map(|n| n as usize),
        Some(all),
        "an unbounded call must report a total equal to what it returned: {unbounded}"
    );
    assert_eq!(unbounded["truncated"], serde_json::json!(false));

    // `limit: 1` used to be a hard validation error, not a bound.
    let bounded = run_via_mcp(db, "clusters", serde_json::json!({ "limit": 1 }));
    let returned = bounded["clusters"].as_array().unwrap().len();
    assert!(
        returned <= 1,
        "the declared bound was not applied: {bounded}"
    );
    assert_eq!(
        bounded["total"].as_u64().map(|n| n as usize),
        Some(all),
        "`total` must count what MATCHED, not what survived the cut: {bounded}"
    );
    assert_eq!(bounded["truncated"], serde_json::json!(all > returned));
}

/// nw-304. A present-but-out-of-range value is a caller bug and must surface
/// as one. `as_u64()` returns None for a negative, so `-1` used to fall
/// through to `unwrap_or_else(configured_result_limit)` and become 50 — the
/// caller was told nothing and got a confident answer to a request they never
/// made.
#[test]
fn mcp_rejects_a_negative_limit_rather_than_defaulting_it() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let baseline = run_via_mcp(db, "brain_tag_graph", serde_json::json!({}));

    // Deliberately not `run_via_mcp`, which asserts success: the point is that
    // this call must FAIL.
    let raw = mcp_raw_frame(db, "brain_tag_graph", serde_json::json!({ "limit": -1 }));
    assert_eq!(
        raw["result"]["isError"],
        serde_json::json!(true),
        "`limit: -1` was accepted. It does not mean 'use the default' — it means the \
         caller made a mistake.\nbaseline for comparison: {baseline}\ngot: {raw}"
    );
}

/// Like `run_via_mcp` but returns the whole frame and does not assert success,
/// for the cases where the correct behaviour IS an error.
fn mcp_raw_frame(db_path: &Path, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
    use std::io::Write as _;
    use std::process::Stdio;

    let frames = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "parity-test", "version": "1" } }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }),
    ];
    let input = frames
        .iter()
        .map(|frame| serde_json::to_string(frame).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let mut child = StdCommand::new(bin_path())
        .args(["mcp", "--db", &db_path.display().to_string()])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn nestweaver mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("failed to read mcp output");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["id"] == serde_json::json!(2))
        .unwrap_or_else(|| panic!("{tool}: no tools/call frame in MCP stdout:\n{stdout}"))
}

/// nw-317 leg 2. `--intent blast-radius` is documented by `brain context
/// --help`, accepted by `QueryIntent::from_str`, accepted on the CLI's direct
/// route — and was rejected through the daemon and on MCP by a JSON-Schema
/// `enum` that restated the parser and disagreed with it. One vocabulary,
/// three routes.
#[test]
fn intent_vocabulary_agrees_across_all_three_routes() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let args = &[
        "brain",
        "context",
        "mainA",
        "--limit",
        "3",
        "--intent",
        "blast-radius",
        "--json",
    ];
    let direct = run_direct(db, args);
    assert!(
        direct.status.success(),
        "direct route rejected a documented --intent value:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );

    let mcp = mcp_raw_frame(
        db,
        "brain_context",
        // `brain_context` takes no `limit` — `token_budget` is its bound.
        // Sending an undeclared key would fail on `additionalProperties`
        // rather than on the enum, which would pass this test for the wrong
        // reason.
        serde_json::json!({ "seeds": ["mainA"], "token_budget": 500, "intent": "blast-radius" }),
    );
    assert!(
        mcp["result"]["isError"] != serde_json::json!(true),
        "MCP rejected `intent: \"blast-radius\"`, which the engine's own parser accepts \
         and the CLI's --help documents. A schema that restates a parser is how the same \
         string came to be valid on `code_context` and invalid on `brain_context`: {mcp}"
    );

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, args);
    assert_eq!(
        direct.status.code(),
        daemon.status.code(),
        "`--intent blast-radius` diverges by route.\ndaemon stderr:\n{}",
        flatten_miette(&daemon.stderr)
    );
    let stderr = flatten_miette(&daemon.stderr);
    assert!(
        !stderr.contains("schema keyword"),
        "a CLI user who never invoked MCP was shown a raw JSON-Schema error: {stderr}"
    );
}

/// nw-660. Every daemon-routed CLI call is schema-validated by the daemon,
/// and `dispatch_err_to_status` mapped EVERY violation to `Status::internal`,
/// so a user input mistake exited 1 as "Internal error" -- indistinguishable
/// from a daemon bug. `read-symbols` with an over-long target is one clap
/// does not bound (only the `read_symbols` schema's `maxLength` does), so it
/// reaches the validator on the daemon route. It must be a usage error (64)
/// that still names the violated constraint.
#[test]
fn a_schema_violation_on_the_daemon_route_is_a_usage_error() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;
    let _guard = DaemonGuard::new(db);
    start_daemon(db);

    let oversized = "x".repeat(513);
    let rejected = run_via_daemon(db, &["read-symbols", &oversized, "--json"]);
    let stderr = flatten_miette(&rejected.stderr);
    assert_eq!(
        rejected.status.code(),
        Some(64),
        "a schema-violating argument is a usage error, not exit 1; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("maxlength"),
        "the message must name the violated constraint: {stderr}"
    );
    assert!(
        !stderr.contains("internal error"),
        "a user input mistake must not be reported as an internal error: {stderr}"
    );

    // COUNTERWEIGHT: the same command with a valid target on the same route
    // is not a usage error.
    let accepted = run_via_daemon(db, &["read-symbols", "mainA", "--json"]);
    assert_eq!(
        accepted.status.code(),
        Some(0),
        "a valid read-symbols call must still succeed; stderr:\n{}",
        flatten_miette(&accepted.stderr)
    );
}

/// nw-217a. The containment guard, generalised from ONE tool to a table.
///
/// nw-217 is the most recurrent defect class in this workspace — "a guard
/// present in one implementation and absent in its twin" — and it decomposes
/// into six shapes that do NOT share one answer. This is the mechanical check
/// for the third and highest-leverage of them: response-shape drift between
/// routes. A key the CLI emits and MCP does not is a field an agent cannot see;
/// the converse is a field a human cannot see.
///
/// `the_mcp_route_does_not_grow_new_disclosure_gaps` has held `stale_check` to
/// this since nw-315 and held nothing else to it, which is how nw-316's three
/// missing `project_context` disclosure fields and nw-347's missing `_meta` on
/// `hubs`/`bridges` both survived a release that spent six commits on route
/// parity. Both of those rows are in this table now, and both fail without the
/// fixes in this branch.
///
/// The assertion is CONTAINMENT against an explicit `KNOWN_GAPS` list, not
/// equality: closing a gap shrinks the set safely, opening a new one fails, and
/// a deliberate asymmetry has to be written down with the reason.
///
/// NOT covered by this, and not claimed: shapes S1 (two dispatch seams — a
/// TYPE, `provenance_seam::Unstamped`), S2 (registry drift — enumeration),
/// S4 (argument-contract drift — the clap/schema cross-check, nw-217b),
/// S5 (guard call-site parity) and S6 (semantic divergence, which needs a
/// fixture that can tell two behaviours apart and is the parity harness, one
/// test at a time).
#[test]
fn no_cli_command_discloses_more_than_its_mcp_twin() {
    /// A gap is `(tool, key path)` with the finding that owns it. EMPTY is the
    /// goal; an entry is a promise, not a permission.
    const KNOWN_GAPS: &[(&str, &str)] = &[];

    // Rows are (CLI argv, MCP tool, MCP arguments). Arguments must be the
    // SAME question on both sides or the diff is about the question, not the
    // route.
    let rows: Vec<(Vec<&str>, &str, serde_json::Value)> = vec![
        (
            vec!["stale-check", "--json"],
            "stale_check",
            serde_json::json!({}),
        ),
        (
            vec!["hubs", "--json", "--top", "3"],
            "hub_nodes",
            serde_json::json!({ "top_n": 3 }),
        ),
        (
            vec!["bridges", "--json", "--top", "3"],
            "bridge_nodes",
            serde_json::json!({ "top_n": 3 }),
        ),
        (
            vec!["brain", "search", "mainA", "--json"],
            "brain_search",
            serde_json::json!({ "query": "mainA" }),
        ),
        (
            vec!["dead-code", "--json"],
            "dead_code",
            serde_json::json!({}),
        ),
        (
            vec!["flow-trace", "mainA", "--json"],
            "flow_trace",
            serde_json::json!({ "symbol": "mainA" }),
        ),
        (
            vec!["blast-radius", "--files", "src/a.js", "--json"],
            "blast_radius",
            serde_json::json!({ "changed_files": ["src/a.js"] }),
        ),
        // nw-218. Needs a note with an inbound wikilink, which
        // `setup_fixture()` alone does not carry — see
        // `setup_fixture_with_vault_note`'s doc comment.
        (
            vec!["backlinks", "Beta", "--json"],
            "backlinks",
            serde_json::json!({ "title": "Beta" }),
        ),
    ];

    let fixture = setup_fixture_with_vault_note();
    let db = &fixture.db_path;
    let mut failures: Vec<String> = Vec::new();

    for (argv, tool, args) in rows {
        let label = argv.join(" ");
        let cli = run_direct(db, &argv);
        assert!(
            cli.status.success(),
            "{label} (direct) failed:\n{}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let cli_json = parse_stdout(&label, &cli);
        let mcp_json = run_via_mcp(db, tool, args);

        let mcp_keys = json_key_paths(&mcp_json);
        let missing: Vec<String> = json_key_paths(&cli_json)
            .into_iter()
            .filter(|key| !mcp_keys.contains(key))
            .filter(|key| !KNOWN_GAPS.contains(&(tool, key.as_str())))
            .collect();
        if !missing.is_empty() {
            failures.push(format!(
                "`{label}` -> `{tool}`: {missing:?}\n  CLI: {cli_json}\n  MCP: {mcp_json}"
            ));
        }
    }

    // `project_context` needs a project, which is why this row could not exist
    // before nw-218 — `setup_fixture` creates none, so both routes answered
    // NOT_FOUND and any comparison passed on two identical failures.
    let project = setup_project_fixture();
    let argv = ["project-context", "demo", "--json", "--token-budget", "400"];
    let cli = run_direct(&project.db_path, &argv);
    assert!(
        cli.status.success(),
        "project-context (direct) failed:\n{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_json = parse_stdout("project-context", &cli);
    let mcp_json = run_via_mcp(
        &project.db_path,
        "project_context",
        serde_json::json!({ "project": "demo", "token_budget": 400 }),
    );
    let mcp_keys = json_key_paths(&mcp_json);
    let missing: Vec<String> = json_key_paths(&cli_json)
        .into_iter()
        .filter(|key| !mcp_keys.contains(key))
        .filter(|key| !KNOWN_GAPS.contains(&("project_context", key.as_str())))
        .collect();
    if !missing.is_empty() {
        failures.push(format!(
            "`project-context` -> `project_context`: {missing:?}\n  CLI: {cli_json}\n  MCP: {mcp_json}"
        ));
    }

    assert!(
        failures.is_empty(),
        "these fields reach a CLI caller and not an MCP one, and they are not in \
         the list of gaps this workspace knowingly left open:\n{}",
        failures.join("\n")
    );
}

/// nw-215(a). `note_get` was MCP-only — an agent could read a note's body but
/// an operator debugging the same graph had no CLI command to reproduce it.
/// `note get` is the new CLI twin; this asserts its direct `--json` output
/// carries exactly the same field set as the MCP tool answers for the same
/// note, in both directions (not mere containment): a field on either side
/// only is the drift this test exists to catch.
#[test]
fn note_get_cli_matches_mcp_shape() {
    let fixture = setup_fixture_with_vault_note();
    let db = &fixture.db_path;

    let cli = run_direct(db, &["note", "get", "Beta", "--json"]);
    assert!(
        cli.status.success(),
        "note get (direct) failed:\n{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_json = parse_stdout("note get", &cli);
    let mcp_json = run_via_mcp(db, "note_get", serde_json::json!({ "title": "Beta" }));

    let mut cli_keys = json_key_paths(&cli_json);
    let mut mcp_keys = json_key_paths(&mcp_json);
    cli_keys.sort();
    mcp_keys.sort();
    assert_eq!(
        cli_keys, mcp_keys,
        "`note get` (CLI) and `note_get` (MCP) emit different keys for the same note.\n\
         CLI: {cli_json}\n  MCP: {mcp_json}"
    );
}

/// nw-215(a). `brain_diff` was MCP-only. `brain diff` is the new CLI twin;
/// this asserts its direct `--json` output carries exactly the same field set
/// as the MCP tool for the same repo, in both directions.
#[test]
fn brain_diff_cli_matches_mcp_shape() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let cli = run_direct(db, &["brain", "diff", "repo", "--json"]);
    assert!(
        cli.status.success(),
        "brain diff (direct) failed:\n{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_json = parse_stdout("brain diff", &cli);
    let mcp_json = run_via_mcp(db, "brain_diff", serde_json::json!({ "repo": "repo" }));

    let mut cli_keys = json_key_paths(&cli_json);
    let mut mcp_keys = json_key_paths(&mcp_json);
    cli_keys.sort();
    mcp_keys.sort();
    assert_eq!(
        cli_keys, mcp_keys,
        "`brain diff` (CLI) and `brain_diff` (MCP) emit different keys for the same repo.\n\
         CLI: {cli_json}\n  MCP: {mcp_json}"
    );
}

/// The structural guard: for a tool with a CLI twin, any key the CLI emits and
/// MCP does not is a field an agent cannot see. The known gaps are listed
/// explicitly with the finding that owns them, and the assertion is
/// CONTAINMENT — closing one shrinks the set safely, opening a new one fails.
///
/// Kept alongside `no_cli_command_discloses_more_than_its_mcp_twin` rather than
/// folded into it: this one names `stale_check` in its failure message, which
/// is the row nw-315 closed, and its docstring records why the `._meta*`
/// entries that used to sit in `KNOWN_GAPS` were INERT.
#[test]
fn the_mcp_route_does_not_grow_new_disclosure_gaps() {
    /// EMPTY, and that is the point. nw-315 owned every entry that used to be
    /// here: `stale_check`'s two summary lists were derived in `src/main.rs`
    /// (twice — once per CLI route) instead of by the tool, so the MCP route,
    /// which calls `tools::dispatch` directly, never saw them.
    ///
    /// The `._meta*` entries that also sat here were INERT and are not evidence
    /// of anything: `stale-check --json` on the direct route emits no `_meta`
    /// at all, so a containment check CLI ⊆ MCP could never have failed on
    /// them. `_meta` on the MCP route is proved by
    /// `the_mcp_route_carries_the_provenance_its_own_instructions_promise`,
    /// which asserts on the field rather than on its absence from a diff.
    const KNOWN_GAPS: &[&str] = &[];

    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let cli = run_direct(db, &["stale-check", "--json"]);
    assert!(
        cli.status.success(),
        "stale-check (direct) failed:\n{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_json = parse_stdout("stale-check", &cli);
    let mcp_json = run_via_mcp(db, "stale_check", serde_json::json!({}));

    let mcp_keys = json_key_paths(&mcp_json);
    let missing: Vec<String> = json_key_paths(&cli_json)
        .into_iter()
        .filter(|key| !mcp_keys.contains(key))
        .filter(|key| !KNOWN_GAPS.contains(&key.as_str()))
        .collect();

    assert!(
        missing.is_empty(),
        "stale_check: these fields reach a CLI caller and not an MCP one, and they are \
         not in the list of gaps this batch knowingly left open: {missing:?}\n\
         CLI: {cli_json}\nMCP: {mcp_json}"
    );
}

/// nw-315. `_meta` was never ADDED on the MCP stdio route — not dropped. The
/// four provenance authors were `src/main.rs` (CLI direct), the federation
/// client (CLI daemon), `http.rs` under a third and namespaced spelling, and
/// stdio: nothing. Meanwhile `SERVER_INSTRUCTIONS` — returned by `initialize`
/// on all three transports — tells the agent "Results include `_meta.sources`
/// indicating which data sources contributed". An agent therefore had no way to
/// learn that its answer was scoped, drawn from a partial source set, or built
/// on stale repos, while the human got all three for free. That is the precise
/// inverse of 8.0.0's "disclose stale rankings to the agent, not just to the
/// human".
///
/// Asserted on the WIRE (a real `nestweaver mcp` process) rather than on
/// `tools::dispatch`, because the unit test one layer down cannot see a
/// serialization step that drops the key.
#[test]
fn the_mcp_route_carries_the_provenance_its_own_instructions_promise() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    for (tool, args) in [
        ("brain_status", serde_json::json!({})),
        ("stale_check", serde_json::json!({})),
        ("dead_code", serde_json::json!({})),
        (
            "detect_changes",
            serde_json::json!({ "changed_files": ["src/a.js"] }),
        ),
        (
            "cross_repo_contracts",
            serde_json::json!({ "name": "mainA" }),
        ),
        ("flow_trace", serde_json::json!({ "symbol": "mainA" })),
    ] {
        let payload = run_via_mcp(db, tool, args);
        let meta = &payload["_meta"];
        assert!(
            meta["sources"].is_array(),
            "{tool}: the MCP response has no `_meta.sources`, but the server's \
             own `initialize` instructions promise the agent \"Results include \
             _meta.sources indicating which data sources contributed\": {payload}"
        );
        for leg in ["scope", "stale_repos"] {
            assert!(
                meta.get(leg).is_some(),
                "{tool}: `_meta` is missing `{leg}`, which the CLI emits — \
                 partial provenance is how an agent learns the wrong thing \
                 confidently: {payload}"
            );
        }
    }
}

/// The `stale_check` half of nw-315, on the wire. MCP returned
/// `[any_needs_reindex, any_stale, repo_count, repos]` where the CLI returned
/// those plus the two pre-summarised lists, so the agent was told "at least one
/// repo needs re-indexing" and had to linearly scan the array to find out
/// which. `needs_reindex_repos` is the field 8.0.0 added as a documented
/// breaking change; it had never reached the MCP surface at all.
#[test]
fn mcp_stale_check_reports_which_repos_not_merely_that_some_do() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let cli = run_direct(db, &["stale-check", "--json"]);
    assert!(
        cli.status.success(),
        "stale-check (direct) failed:\n{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_json = parse_stdout("stale-check", &cli);
    let mcp_json = run_via_mcp(db, "stale_check", serde_json::json!({}));

    for field in ["stale_repos", "needs_reindex_repos"] {
        assert_eq!(
            mcp_json[field], cli_json[field],
            "stale_check: `{field}` differs between the CLI and MCP routes — \
             the agent cannot act on a summary it is not given.\nCLI: \
             {cli_json}\nMCP: {mcp_json}"
        );
    }
}

// ─── nw-218: memory tools, backlinks, brain_status, cross_repo_contracts ────
//
// Six items from the "still uncovered" list. `suggest_links` is deliberately
// absent: there is no `suggest_links` MCP tool (verified against
// `all_tool_schemas_undecorated()`), so there is no CLI-vs-MCP question to
// ask of it. The three memory tools carry a known shape-AND-limit divergence
// between routes, filed separately as nw-485 rather than fixed here — each
// row below compares ONLY the fields both routes emit and cites nw-485 at the
// point that matters, per that item's own split: "the coverage rows (Task
// 6.1) don't hide a behaviour bug; 6.1 compares only the fields both routes
// emit and cites this item."

/// nw-218. `backlinks` direct-vs-daemon, in addition to its new row in
/// `no_cli_command_discloses_more_than_its_mcp_twin` above. That row only
/// catches the CLI disclosing MORE than MCP (a one-directional containment
/// check, like every other row in that table); this is the ordinary
/// direct-vs-daemon byte/value parity check nw-218 asks for, and it fails if
/// EITHER route's answer is replaced with `{}` — the direct route's fallback
/// already calls the same `nestweaver_mcp::tools::dispatch("backlinks", ...)`
/// the daemon and MCP routes call (`src/main.rs`'s `Commands::Backlinks` arm),
/// so this mostly guards against a FUTURE divergence: a renderer that stops
/// sharing that dispatch, or a daemon RPC that maps `target` differently.
#[test]
fn parity_backlinks_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    check_parity_json_semantic(&fixture.db_path, "backlinks", &["backlinks", "Beta"]);
}

/// nw-215(a). `note get` direct-vs-daemon: the new CLI twin of the MCP-only
/// `note_get` tool must answer identically (human and `--json`) whether or
/// not a daemon owns the database, the same guarantee every other CLI twin
/// in this file carries. The direct route's fallback calls the same
/// `nestweaver_mcp::tools::dispatch("note_get", ...)` the daemon RPC
/// (`get_note`) and the MCP tool call, so this guards against a future
/// divergence between them.
#[test]
fn parity_note_get_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    check_parity_json_semantic(&fixture.db_path, "note get", &["note", "get", "Beta"]);
}

/// nw-215(a). `brain diff` direct-vs-daemon: the new CLI twin of the
/// MCP-only `brain_diff` tool. The fixture's single commit means base and
/// head SHAs are equal, so both routes answer the trivial "graph is up to
/// date with HEAD" shape — still a real parity check, since it fails if
/// either route's dispatch diverges from `tool_brain_diff`.
#[test]
fn parity_brain_diff_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity_json_semantic(&fixture.db_path, "brain diff", &["brain", "diff", "repo"]);
}

/// nw-548 direct-vs-daemon: an unknown `--repo` must refuse identically
/// (same exit code, same "not found" naming) whether or not a daemon owns
/// the database. `check_parity_json_semantic` cannot be used here — it
/// requires BOTH routes to succeed — so this uses `check_parity_of_refusal`,
/// the sibling helper for a refusal that must match across routes.
#[test]
fn parity_blast_radius_unknown_repo_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity_of_refusal(
        &fixture.db_path,
        "blast-radius --repo <unknown>",
        &[
            "blast-radius",
            "--files",
            "src/a.js",
            "--repo",
            "no-such-repo",
        ],
        "not found in graph",
    );
}

/// nw-553 direct-vs-daemon: same shape as the blast-radius row above, for
/// `brain diff <unknown repo>`.
#[test]
fn parity_brain_diff_unknown_repo_direct_vs_daemon() {
    let fixture = setup_fixture();
    check_parity_of_refusal(
        &fixture.db_path,
        "brain diff <unknown repo>",
        &["brain", "diff", "nosuchrepo"],
        "not found in graph",
    );
}

/// nw-524 direct-vs-daemon: a uid absent from the graph must refuse
/// identically on both routes.
#[test]
fn parity_memory_related_missing_uid_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    check_parity_of_refusal(
        &fixture.db_path,
        "memory related <missing uid>",
        &["memory", "related", "note:does-not-exist"],
        "not found",
    );
}

/// nw-481 direct-vs-daemon: `impact <substring>` must land at the same
/// not_found/exit-2 refusal on both routes. `check_parity_of_refusal` only
/// asserts the exit code and a shared stderr substring, not the `did_you_mean`
/// JSON payload itself -- the direct-vs-daemon `did_you_mean` VALUE parity is
/// covered separately below, since `check_parity_json_semantic` cannot be
/// used on a non-zero exit.
#[test]
fn parity_impact_substring_not_found_direct_vs_daemon() {
    let fixture = setup_fixture();
    // "not found" rather than the looser "found": the direct and daemon
    // routes used to print genuinely different sentences here ("Symbol '…'
    // not found." vs. "No symbol found: '…'.", which shares only "found"),
    // and are now unified onto one message
    // (`parity_impact_substring_not_found_text_is_on_stderr_via_daemon`
    // pins the exact text and did_you_mean suggestions on both routes).
    check_parity_of_refusal(
        &fixture.db_path,
        "impact <substring>",
        &["impact", "helper"],
        "not found",
    );
}

/// nw-481: the `did_you_mean` JSON payload itself, compared value-for-value
/// between the direct and daemon routes (not just exit code / stderr
/// substring, which `parity_impact_substring_not_found_direct_vs_daemon`
/// already covers).
#[test]
fn parity_impact_substring_not_found_did_you_mean_payload_matches() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let direct = run_direct(db, &["impact", "helper", "--json"]);
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, &["impact", "helper", "--json"]);

    for (route, output) in [("direct", &direct), ("daemon", &daemon)] {
        assert_eq!(
            output.status.code(),
            Some(2),
            "impact <substring> ({route}) must be exit 2 (not_found): {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let parse = |raw: &Output| -> serde_json::Value {
        serde_json::from_slice(&raw.stdout).unwrap_or_else(|e| {
            panic!(
                "impact --json stdout must be valid JSON even on not_found: {e}\n{}",
                String::from_utf8_lossy(&raw.stdout)
            )
        })
    };
    let direct_json = parse(&direct);
    let daemon_json = parse(&daemon);
    let sorted = |value: &serde_json::Value| -> Vec<String> {
        let mut names: Vec<String> = value["did_you_mean"]
            .as_array()
            .unwrap_or_else(|| panic!("expected did_you_mean array: {value}"))
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        sorted(&direct_json),
        sorted(&daemon_json),
        "did_you_mean diverged between direct and daemon routes\ndirect: {direct_json}\n\
         daemon: {daemon_json}"
    );
}

/// nw-481 review follow-up: the CLI-level not-found stderr assertion for
/// `impact` was hollow on the DAEMON route -- the direct route already
/// printed to stderr before this batch, so a test only proves something on
/// the route that changed. This exercises `run_via_daemon` directly (not
/// `check_parity_of_refusal`, which only asserts a shared substring) and
/// pins: stdout is EMPTY, the not-found sentence and the did_you_mean
/// suggestions are on stderr, and the message matches the direct route's
/// (the two used to differ: "No symbol found: '…'." on the daemon route vs.
/// "Symbol '…' not found." on the direct route -- now unified, since nothing
/// pinned either spelling).
#[test]
fn parity_impact_substring_not_found_text_is_on_stderr_via_daemon() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    // DIRECT run happens BEFORE the daemon starts, matching this file's
    // documented ordering invariant -- calling `run_direct` after the
    // daemon is up makes the direct route print an "escape hatch" warning
    // banner ahead of the same text, which would fail the byte-comparison
    // below for a reason that has nothing to do with the not-found message.
    let direct = run_direct(db, &["impact", "helper"]);

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, &["impact", "helper"]);

    assert_eq!(
        daemon.status.code(),
        Some(2),
        "impact <substring> (daemon, text) must be exit 2 (not_found): {}",
        String::from_utf8_lossy(&daemon.stderr)
    );
    assert!(
        String::from_utf8_lossy(&daemon.stdout).trim().is_empty(),
        "impact's not-found text must not be on stdout via the daemon route: {:?}",
        String::from_utf8_lossy(&daemon.stdout)
    );
    let stderr = String::from_utf8_lossy(&daemon.stderr);
    assert!(
        stderr.contains("Symbol 'helper' not found."),
        "unexpected not-found text on the daemon route: {stderr:?}"
    );
    assert!(
        stderr.contains("Did you mean:")
            && stderr.contains("helperB")
            && stderr.contains("helperC"),
        "the daemon route's text mode must surface did_you_mean suggestions too: {stderr:?}"
    );

    // Same message, same suggestions as the direct route -- the two routes
    // used to print genuinely different sentences here.
    assert_eq!(
        String::from_utf8_lossy(&daemon.stderr),
        String::from_utf8_lossy(&direct.stderr),
        "the daemon and direct routes must render identical not-found text"
    );
}

/// nw-218. `brain_status` had no direct-vs-daemon VALUE comparison in this
/// file — only the provenance-only sweep above (`_meta.sources`/`scope`/
/// `stale_repos` presence) and a separate KEY-SET schema test in
/// `tests/daemon_test.rs`
/// (`brain_status_json_schema_parity_between_daemon_and_direct_paths`). This
/// adds the value-level check the design called for: `repos[]`/`vaults[]`
/// membership, order-independent (`list_repos`/`list_vaults` issue no
/// `ORDER BY`, the same reasoning `stale_repos_is_the_same_list_on_every_route`
/// already relies on), plus the plain counts both routes must agree on.
///
/// `degraded_components` is EXPECTED to differ and is asserted on BY NAME
/// rather than ignored via a `KNOWN_GAPS`-style skip: the direct/no-daemon
/// route always discloses `daemon_runtime` (`mark_brain_status_daemon_bypassed`),
/// while per merged PR #394 a daemon-served answer discloses `semantic` only
/// when its own embedder is not ready, and never `daemon_runtime`. Asserting
/// the allowed values explicitly (rather than skipping the field) still fails
/// if a THIRD, undocumented component shows up on either route.
#[test]
fn parity_brain_status_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    let db = &fixture.db_path;
    let args = &["brain", "status", "--json"];

    let direct = run_direct(db, args);
    assert!(
        direct.status.success(),
        "brain status (direct) failed:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let direct_json = parse_stdout("brain status (direct)", &direct);

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, args);
    assert!(
        daemon.status.success(),
        "brain status (daemon) failed:\n{}",
        flatten_miette(&daemon.stderr)
    );
    assert_both_ran_for_real("brain status", "json", &direct, &daemon);
    let daemon_json = parse_stdout("brain status (daemon)", &daemon);

    // `repos[]` rows carry `uid`, `display_name`, `url`, `sha` and
    // `exclusion_inventory` (see `brain_status_repo_inventory`); `url` is still
    // the identity compared because the sets are url-keyed.
    let repo_urls = |value: &serde_json::Value| -> std::collections::BTreeSet<String> {
        value["repos"]
            .as_array()
            .unwrap_or_else(|| panic!("`repos` must be an array: {value}"))
            .iter()
            .map(|r| r["url"].as_str().unwrap_or("?").to_string())
            .collect()
    };
    let vault_uids = |value: &serde_json::Value| -> std::collections::BTreeSet<String> {
        value["vaults"]
            .as_array()
            .unwrap_or_else(|| panic!("`vaults` must be an array: {value}"))
            .iter()
            .map(|v| v["uid"].as_str().unwrap_or("?").to_string())
            .collect()
    };

    // Counterweight: the fixture actually has one repo and one vault, so an
    // empty-set comparison could not distinguish a real answer from a `{}`
    // stand-in on either side.
    let direct_repos = repo_urls(&direct_json);
    assert!(
        !direct_repos.is_empty(),
        "the fixture must index at least one repo, or this proves nothing: {direct_json}"
    );
    assert_eq!(
        direct_repos,
        repo_urls(&daemon_json),
        "brain_status: the two routes disagree about which repos are indexed\n\
         direct: {direct_json}\ndaemon: {daemon_json}"
    );
    let direct_vaults = vault_uids(&direct_json);
    assert!(
        !direct_vaults.is_empty(),
        "the fixture must register at least one vault, or this proves nothing: {direct_json}"
    );
    assert_eq!(
        direct_vaults,
        vault_uids(&daemon_json),
        "brain_status: the two routes disagree about which vaults are registered\n\
         direct: {direct_json}\ndaemon: {daemon_json}"
    );

    // Plain counts, unlike the daemon-runtime fields below, are not
    // transport-dependent and must agree exactly.
    for field in ["vault_count", "repo_count", "notes", "tags", "wikilinks"] {
        assert_eq!(
            direct_json[field], daemon_json[field],
            "brain_status: `{field}` differs between routes\ndirect: {direct_json}\n\
             daemon: {daemon_json}"
        );
    }

    // The ALLOWED difference, named rather than ignored.
    assert_eq!(
        direct_json["degraded_components"],
        serde_json::json!(["daemon_runtime"]),
        "the direct (--no-daemon) route must disclose the bypass: {direct_json}"
    );
    let daemon_degraded = daemon_json["degraded_components"]
        .as_array()
        .unwrap_or_else(|| panic!("`degraded_components` must be an array: {daemon_json}"));
    for component in daemon_degraded {
        assert_eq!(
            component.as_str(),
            Some("semantic"),
            "a daemon-served brain_status may only disclose `semantic` degradation \
             (PR #394), and never while it did not take the direct bypass; got an \
             unexpected component: {daemon_json}"
        );
    }
}

/// nw-486. Both `cross-repo-refs` routes dispatch through
/// `cross_repo_contracts`, so JSON type, keys, and row set (including
/// `link_type: "contract"`) must match. The fixture writes an
/// IMPLEMENTS_CONTRACT edge; dropping that query on one route fails this.
#[test]
fn parity_cross_repo_refs_direct_vs_daemon() {
    let fixture = setup_cross_repo_fixture();
    let db = &fixture.db_path;
    let args = &["cross-repo-refs", "sharedHandler", "--json"];

    let direct = run_direct(db, args);
    assert!(
        direct.status.success(),
        "cross-repo-refs (direct) failed:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let mut direct_json = parse_stdout("cross-repo-refs (direct)", &direct);
    round_floats(&mut direct_json);

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, args);
    assert!(
        daemon.status.success(),
        "cross-repo-refs (daemon) failed:\n{}",
        flatten_miette(&daemon.stderr)
    );
    assert_both_ran_for_real("cross-repo-refs", "json", &direct, &daemon);
    let mut daemon_json = parse_stdout("cross-repo-refs (daemon)", &daemon);
    round_floats(&mut daemon_json);

    assert!(
        direct_json.is_object(),
        "direct route must print the MCP envelope, not a bare array: {direct_json}"
    );
    assert_eq!(
        direct_json, daemon_json,
        "cross-repo-refs: the two routes disagree on JSON\ndirect: {direct_json}\ndaemon: {daemon_json}"
    );
    let rows = direct_json["contracts"]
        .as_array()
        .unwrap_or_else(|| panic!("envelope must carry `contracts`: {direct_json}"));
    assert!(
        rows.iter().any(|row| row["link_type"] == "shared_import"),
        "fixture must still emit the cross-repo link: {direct_json}"
    );
    assert!(
        rows.iter().any(|row| row["link_type"] == "contract"),
        "fixture must emit a contract-implementation row on BOTH routes: {direct_json}"
    );
}

/// nw-485. Both routes dispatch through `brain_memory_lint`, so the envelope
/// (`limit`, `*_total`, truncated category arrays) must match.
#[test]
fn parity_memory_lint_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    add_unresolved_wikilink_notes(&fixture, 3);
    check_parity_json_semantic(&fixture.db_path, "memory lint", &["memory", "lint"]);
    check_parity_json_semantic(
        &fixture.db_path,
        "memory lint --limit 1",
        &["memory", "lint", "--limit", "1"],
    );
    let capped = run_direct(
        &fixture.db_path,
        &["memory", "lint", "--json", "--limit", "1"],
    );
    assert!(
        capped.status.success(),
        "memory lint --limit 1 failed:\n{}",
        String::from_utf8_lossy(&capped.stderr)
    );
    let capped_json = parse_stdout("memory lint --limit 1", &capped);
    assert_eq!(capped_json["limit"], serde_json::json!(1));
    let total = capped_json["broken_wikilinks_total"]
        .as_u64()
        .unwrap_or_else(|| panic!("broken_wikilinks_total must be present: {capped_json}"));
    let returned = capped_json["broken_wikilinks"].as_array().unwrap().len() as u64;
    assert_eq!(
        returned, 1,
        "limit 1 must return one row, not the whole category: {capped_json}"
    );
    assert!(
        total > 1,
        "the fixture must exceed the cap or truncation is unproven: total={total} {capped_json}"
    );
}

/// nw-485. Same shared MCP envelope on both routes, including
/// `proposals_total` / `proposals_returned`.
#[test]
fn parity_memory_consolidate_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    check_parity_json_semantic(
        &fixture.db_path,
        "memory consolidate",
        &["memory", "consolidate"],
    );
}

/// nw-485. Direct used to print a bare neighbour array; both routes now
/// print `{depth, related, total, returned, truncated}`.
#[test]
fn parity_memory_related_direct_vs_daemon() {
    let fixture = setup_fixture_with_vault_note();
    let db = &fixture.db_path;
    let backlinks = run_via_mcp(db, "backlinks", serde_json::json!({ "title": "Beta" }));
    let alpha_uid = backlinks["backlinks"][0]["source_note_uid"]
        .as_str()
        .unwrap_or_else(|| panic!("fixture must have one backlink from Alpha to Beta: {backlinks}"))
        .to_string();
    check_parity_json_semantic(
        db,
        "memory related",
        &["memory", "related", alpha_uid.as_str()],
    );
    let related = run_direct(db, &["memory", "related", alpha_uid.as_str(), "--json"]);
    assert!(
        related.status.success(),
        "memory related failed:\n{}",
        String::from_utf8_lossy(&related.stderr)
    );
    let related_json = parse_stdout("memory related", &related);
    let neighbours = related_json["related"]
        .as_array()
        .unwrap_or_else(|| panic!("envelope must carry `related`: {related_json}"));
    assert!(
        !neighbours.is_empty(),
        "fixture must emit at least one typed neighbour or envelope equality is vacuous: {related_json}"
    );
}

/// nw-347. `_meta` is a promise `SERVER_INSTRUCTIONS` makes on every route, and
/// three of the four CLI emitters break it. `print_ranking_json` (`hubs`,
/// `bridges`) has no `_meta` parameter at all, and the `bridges` daemon leg
/// actively runs `strip_hybrid_meta` over the envelope before rendering it —
/// so the daemon's own stamp is discarded and the renderer has nothing to put
/// back. Meanwhile `hub_nodes`/`bridge_nodes` over MCP carry one, because
/// `tools::dispatch` stamps.
///
/// Asserted CLI-vs-MCP rather than CLI-vs-CLI because MCP is the route with no
/// presentation layer above the tool: whatever the CLI does not print, the
/// human never learns, and the two surfaces are documented to agree.
#[test]
fn every_json_cli_surface_carries_the_provenance_mcp_carries() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    for (argv, tool, args) in [
        (
            vec!["hubs", "--json", "--top", "3"],
            "hub_nodes",
            serde_json::json!({ "top_n": 3 }),
        ),
        (
            vec!["bridges", "--json", "--top", "3"],
            "bridge_nodes",
            serde_json::json!({ "top_n": 3 }),
        ),
        (
            vec!["brain", "search", "mainA", "--json"],
            "brain_search",
            serde_json::json!({ "query": "mainA" }),
        ),
    ] {
        let label = argv.join(" ");
        let cli = run_direct(db, &argv);
        assert!(
            cli.status.success(),
            "{label} failed:\n{}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let cli_json = parse_stdout(&label, &cli);
        let mcp_json = run_via_mcp(db, tool, args);

        assert!(
            cli_json["_meta"]["sources"].is_array(),
            "`{label}` --json carries no `_meta`, while `{tool}` over MCP does. A \
             renderer that rebuilds from a typed struct dropped the field the tool \
             layer was given one author for (nw-315/nw-347): {cli_json}"
        );
        for leg in ["scope", "stale_repos"] {
            assert!(
                cli_json["_meta"].get(leg).is_some(),
                "`{label}`: partial provenance is how a caller learns the wrong \
                 thing confidently: {cli_json}"
            );
        }
        assert_eq!(
            cli_json["_meta"], mcp_json["_meta"],
            "`{label}`: the CLI and MCP disagree about where the same answer came \
             from"
        );
    }
}

/// nw-347, the sharpest leg: the split is INSIDE one command. `brain search
/// --json` prints `tools::dispatch`'s stamped payload verbatim on the direct
/// route (`src/main.rs`, the `BrainCommands::Search` direct leg) and rebuilds
/// field-by-field from `nestweaver_proto::BrainSearchResponse` on the daemon
/// route (`render_brain_search_response`), and that proto has no `_meta` field.
/// So the SHAPE of the answer tracks whether a daemon happens to be running
/// rather than what the caller asked for — nw-108's defect recurring on the
/// provenance field, on the DEFAULT route.
#[test]
fn brain_search_json_has_one_shape_whether_or_not_a_daemon_is_running() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;
    let argv = ["brain", "search", "mainA", "--json"];

    let direct = run_direct(db, &argv);
    assert!(
        direct.status.success(),
        "brain search (direct) failed:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let direct_json = parse_stdout("brain search (direct)", &direct);

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, &argv);
    assert!(
        daemon.status.success(),
        "brain search (daemon) failed:\n{}",
        flatten_miette(&daemon.stderr)
    );
    let daemon_json = parse_stdout("brain search (daemon)", &daemon);

    assert_eq!(
        direct_json["_meta"].is_object(),
        daemon_json["_meta"].is_object(),
        "`brain search --json` emits `_meta` on one route and not the other, so a \
         caller parsing the response has to know which transport answered.\n\
         direct: {direct_json}\ndaemon: {daemon_json}"
    );
    assert!(
        daemon_json["_meta"]["sources"].is_array(),
        "the daemon route lost the provenance the proto boundary could not \
         carry: {daemon_json}"
    );
}

/// nw-259(b). `--token-budget` got `range(1..=16000)` to match its schema;
/// `--limit`, declared six lines below it, got nothing — while `code_context`'s
/// schema carries `maximum: 5000` (with a comment explaining that the tool asks
/// for `limit + 1` and an unbounded value overflows it) and the daemon proxy
/// validates against that schema. So the same invocation was accepted or
/// rejected by whether a daemon happened to be running: the bound was a
/// property of the transport, not of the contract.
#[test]
fn context_limit_is_bounded_identically_on_both_routes() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;
    let args = &["context", "mainA", "--limit", "6000"];

    let direct = run_direct(db, args);

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, args);

    assert_eq!(
        direct.status.code(),
        daemon.status.code(),
        "`--limit 6000` is rejected on one route and accepted on the other.\n\
         direct ({:?}):\n{}\ndaemon ({:?}):\n{}",
        direct.status.code(),
        flatten_miette(&direct.stderr),
        daemon.status.code(),
        flatten_miette(&daemon.stderr)
    );
    assert_eq!(
        direct.status.code(),
        Some(64),
        "an out-of-range argument is a USAGE error; `--token-budget` already \
         classifies it that way on this same command"
    );

    // Counterweight: a value INSIDE the bound must still be accepted on both,
    // or a parser with the wrong range would satisfy the above.
    let ok_args = &["context", "mainA", "--limit", "5000"];
    assert!(
        run_direct(db, ok_args).status.success(),
        "5000 is the schema's maximum and must be accepted"
    );
    assert!(run_via_daemon(db, ok_args).status.success());
}

/// nw-259(a), machine route. **Which cap cut** must be readable by a consumer
/// that cannot read prose.
///
/// The human route already names the cause — `TRUNCATED by --token-budget 200
/// — raise it for more` versus `TRUNCATED at limit 5 — pass --limit for more`
/// — but that disclosure lived only in the `--stats` string. `--json` emitted
/// `{"total": 576, "limit": 5000, "truncated": true}` for a cut the BUDGET
/// made, so an agent read "truncated at limit 5000", raised `--limit`, and got
/// the same rows back. That is the wrong-remedy defect nw-259 exists to close,
/// still live for every script and every agent — the audience with no prose to
/// fall back on.
///
/// Asserted on all three routes, because the direct path, the daemon path and
/// the MCP tool each decide this independently and a fix to one is how they
/// diverged before.
#[test]
fn context_truncation_names_the_cause_on_every_route() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    // A LIMIT cut: the budget is roomy, so only `--limit` can have cut.
    let by_limit = ["context", "mainA", "--json", "--limit", "1"];
    // A BUDGET cut: the limit is the schema maximum and cannot bite, so only
    // the budget can have cut. This is the case that reported `limit`.
    let by_budget = [
        "context",
        "mainA",
        "--json",
        "--limit",
        "5000",
        "--token-budget",
        "1",
    ];
    // BOTH fired. The budget cut LAST, so raising `--limit` alone cannot get
    // past it — naming the limit here is the wrong remedy.
    let by_both = [
        "context",
        "mainA",
        "--json",
        "--limit",
        "1",
        "--token-budget",
        "1",
    ];
    // Neither fired: the field must not accuse a cap that did nothing.
    let uncapped = ["context", "mainA", "--json", "--limit", "5000"];

    let assert_cause =
        |route: &str, payload: &serde_json::Value, expected: Option<&str>| match expected {
            Some(cause) => {
                assert_eq!(
                    payload["truncated"],
                    serde_json::json!(true),
                    "{route}: the cap must actually bite or this proves nothing: {payload}"
                );
                assert_eq!(
                    payload.get("truncated_by").and_then(|v| v.as_str()),
                    Some(cause),
                    "{route}: a consumer cannot tell WHICH cap cut, so it will raise the \
                     wrong knob and get the same rows: {payload}"
                );
            }
            None => {
                assert_ne!(
                    payload["truncated"],
                    serde_json::json!(true),
                    "{route}: nothing was capped: {payload}"
                );
                assert!(
                    payload
                        .get("truncated_by")
                        .is_none_or(serde_json::Value::is_null),
                    "{route}: a complete answer must not blame a cap: {payload}"
                );
            }
        };

    // ── Route 1: direct ──
    for (args, expected) in [
        (&by_limit[..], Some("limit")),
        (&by_budget[..], Some("token_budget")),
        (&by_both[..], Some("token_budget")),
        (&uncapped[..], None),
    ] {
        let out = run_direct(db, args);
        assert!(
            out.status.success(),
            "context (direct) {args:?} failed:\n{}",
            flatten_miette(&out.stderr)
        );
        assert_cause(
            &format!("direct {args:?}"),
            &parse_stdout("context (direct)", &out),
            expected,
        );
    }

    // ── Route 3: MCP, before the daemon takes the DB lock ──
    //
    // `code_context` has ONE cap, so `truncated: true` is unambiguous there
    // *today* — but the CLI's daemon route parses this very payload and then
    // applies its own budget on top, so the cause has to be IN the payload for
    // route 2 to be able to override it rather than recompute it.
    let mcp_capped = run_via_mcp(
        db,
        "code_context",
        serde_json::json!({ "seeds": ["mainA"], "limit": 1 }),
    );
    assert_cause("mcp code_context limit=1", &mcp_capped, Some("limit"));
    let mcp_uncapped = run_via_mcp(
        db,
        "code_context",
        serde_json::json!({ "seeds": ["mainA"], "limit": 5000 }),
    );
    assert_cause("mcp code_context limit=5000", &mcp_uncapped, None);

    // ── Route 2: daemon ──
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    for (args, expected) in [
        (&by_limit[..], Some("limit")),
        (&by_budget[..], Some("token_budget")),
        (&by_both[..], Some("token_budget")),
        (&uncapped[..], None),
    ] {
        let out = run_via_daemon(db, args);
        assert!(
            out.status.success(),
            "context (daemon) {args:?} failed:\n{}",
            flatten_miette(&out.stderr)
        );
        assert_cause(
            &format!("daemon {args:?}"),
            &parse_stdout("context (daemon)", &out),
            expected,
        );
    }
}

/// nw-259(a), the human half. `--stats` is OFF by default.
///
/// The truncation clause was built into the `--stats` line, so the DEFAULT
/// human output of a capped `context` was byte-identical to a complete one:
/// the reader saw `Connected (1 symbols, ranked by relevance)` and had nothing
/// to compare it against. Disclosure that only appears under an opt-in flag is
/// the same silence the cap was supposed to stop being.
///
/// Asserted with `--stats` absent on purpose. The counterweight is the second
/// half: an UNCAPPED run must stay quiet, or printing the notice
/// unconditionally would satisfy the first assertion.
#[test]
fn a_capped_context_says_so_with_stats_off() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let capped = run_direct(db, &["context", "mainA", "--limit", "1"]);
    let stdout = String::from_utf8_lossy(&capped.stdout);
    assert!(
        stdout.contains("TRUNCATED at limit 1"),
        "a capped result renders identically to a complete one with `--stats` \
         off, which is the whole defect:\n{stdout}"
    );
    assert!(
        stdout.contains("pass --limit for more"),
        "the notice must carry the remedy, not just the fact:\n{stdout}"
    );

    let budgeted = run_direct(
        db,
        &["context", "mainA", "--limit", "5000", "--token-budget", "1"],
    );
    let stdout = String::from_utf8_lossy(&budgeted.stdout);
    assert!(
        stdout.contains("--token-budget"),
        "the human notice must name the cap that actually cut, exactly as the \
         `--stats` line does — they read the SAME field:\n{stdout}"
    );
    assert!(
        !stdout.contains("pass --limit for more"),
        "a budget cut prescribed `--limit`, which cannot change the outcome:\n{stdout}"
    );

    let complete = run_direct(db, &["context", "mainA", "--limit", "5000"]);
    let stdout = String::from_utf8_lossy(&complete.stdout);
    assert!(
        !stdout.contains("TRUNCATED"),
        "nothing was capped, so nothing may be claimed:\n{stdout}"
    );
}

/// Where else does the property hold? `summary` — TWO caps, one boolean.
///
/// A `summary` result can be cut by the level's generator cap (500 symbols, 50
/// clusters, 30 hubs — none of them a knob the caller passed) or by
/// `--token-budget`, and both routes reported a single `truncated` for both.
/// The remedies are different — narrow with `--target`, or raise the budget —
/// so `truncated: true` alone leaves a consumer guessing.
///
/// Named as INDEPENDENT booleans, not as `context`'s single `truncated_by`
/// string, because these two caps do not compose in an order: both remedies
/// stay useful when both fire. That is `brain_impact`'s existing shape
/// (`truncated_by_depth` / `truncated_by_threshold`), not a new one.
#[test]
fn summary_names_which_cap_cut_on_both_routes() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let cli = run_direct(
        db,
        &[
            "summary",
            "--level",
            "file",
            "--json",
            "--token-budget",
            "1",
        ],
    );
    assert!(
        cli.status.success(),
        "summary (direct) failed:\n{}",
        flatten_miette(&cli.stderr)
    );
    let payload = parse_stdout("summary (direct)", &cli);
    assert_eq!(
        payload["truncated"],
        serde_json::json!(true),
        "the budget must bite or this proves nothing: {payload}"
    );
    assert_eq!(
        payload["truncated_by_budget"],
        serde_json::json!(true),
        "a budget cut must say so: {payload}"
    );
    assert_eq!(
        payload["truncated_by_cap"],
        serde_json::json!(false),
        "the generator cap did not fire; blaming it sends the caller to \
         `--target`, which cannot help here: {payload}"
    );

    let mcp = run_via_mcp(
        db,
        "get_summary",
        serde_json::json!({ "level": "file", "token_budget": 1 }),
    );
    assert_eq!(
        mcp["truncated"],
        serde_json::json!(true),
        "the budget must bite on the MCP route too: {mcp}"
    );
    assert_eq!(
        mcp["truncated_by_budget"],
        serde_json::json!(true),
        "the agent-facing route is the one with no prose to fall back on: {mcp}"
    );
    assert_eq!(mcp["truncated_by_cap"], serde_json::json!(false));

    // Counterweight: an unbounded run must set neither, or hardcoding `true`
    // would satisfy everything above.
    let roomy = run_direct(
        db,
        &[
            "summary",
            "--level",
            "file",
            "--json",
            "--token-budget",
            "0",
        ],
    );
    let payload = parse_stdout("summary (unbounded)", &roomy);
    assert_eq!(payload["truncated"], serde_json::json!(false), "{payload}");
    assert_eq!(
        payload["truncated_by_budget"],
        serde_json::json!(false),
        "{payload}"
    );
    assert_eq!(
        payload["truncated_by_cap"],
        serde_json::json!(false),
        "{payload}"
    );
}

/// nw-353. `brain context` is the most-called retrieval surface in the
/// catalogue and its MACHINE routes cannot say they were cut. `budgeted_cut`
/// computes the cut count, the caller keeps only the slice index, and
/// `result.connected.len()` — the pre-cap total, in scope on the line above —
/// is dropped. A capped answer is then byte-indistinguishable from a complete
/// one.
///
/// The HUMAN route already discloses: `print_brain_context_text` prints
/// `Connected (N of M, ...)`. So this is nw-259(a)'s shape exactly — the
/// human sees the cap and the agent does not — and the fix has a local model
/// to copy rather than a design to invent.
///
/// The counterweight is the last block: an UNCAPPED call must report
/// `truncated: false` with `returned == total` and blame no cap, or a fix
/// that flags unconditionally passes.
#[test]
fn brain_context_discloses_that_it_was_cut_on_every_machine_route() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let assert_bounded = |route: &str, payload: &serde_json::Value, cut: bool| {
        for key in ["returned", "total", "truncated"] {
            assert!(
                payload.get(key).is_some(),
                "{route}: `{key}` absent — a capped answer is byte-identical to a \
                 complete one: {payload}"
            );
        }
        let returned = payload["returned"].as_u64().unwrap();
        let total = payload["total"].as_u64().unwrap();
        assert_eq!(
            returned,
            payload["connected"].as_array().unwrap().len() as u64,
            "{route}: `returned` must be the length of the list actually returned: {payload}"
        );
        assert_eq!(
            payload["truncated"],
            serde_json::json!(returned < total),
            "{route}: `truncated` must agree with the counts beside it: {payload}"
        );
        assert_eq!(
            payload["truncated"],
            serde_json::json!(cut),
            "{route}: expected truncated={cut}: {payload}"
        );
    };

    // ── CLI direct, cut by --limit ──
    let capped = run_direct(db, &["brain", "context", "mainA", "--json", "--limit", "1"]);
    assert!(
        capped.status.success(),
        "{}",
        flatten_miette(&capped.stderr)
    );
    let capped = parse_stdout("brain context (direct, limit 1)", &capped);
    assert_bounded("direct --limit 1", &capped, true);
    assert_eq!(
        capped.get("truncated_by").and_then(|v| v.as_str()),
        Some("limit"),
        "a consumer that cannot tell WHICH cap cut raises the wrong knob: {capped}"
    );

    // ── CLI direct, cut by --token-budget; both caps apply; the smaller budget binds ──
    let by_budget = run_direct(
        db,
        &[
            "brain",
            "context",
            "mainA",
            "--json",
            "--limit",
            "1",
            "--token-budget",
            "1",
        ],
    );
    assert!(
        by_budget.status.success(),
        "{}",
        flatten_miette(&by_budget.stderr)
    );
    let by_budget = parse_stdout("brain context (direct, both caps)", &by_budget);
    assert_bounded("direct --limit 1 --token-budget 1", &by_budget, true);
    assert_eq!(
        by_budget.get("truncated_by").and_then(|v| v.as_str()),
        Some("token_budget"),
        "the budget is tighter than --limit here, so naming --limit is the \
         wrong remedy: {by_budget}"
    );

    // ── MCP ──
    let mcp = run_via_mcp(
        db,
        "brain_context",
        serde_json::json!({ "seeds": ["mainA"], "token_budget": 1 }),
    );
    assert_bounded("mcp token_budget=1", &mcp, true);
    assert_eq!(
        mcp.get("truncated_by").and_then(|v| v.as_str()),
        Some("token_budget"),
        "the MCP route has exactly one cap and must still name it: {mcp}"
    );

    // ── CLI via daemon — the route this test's NAME already claimed ──
    //
    // nw-353 fixed `tool_brain_context` and the CLI's DIRECT arm and stopped.
    // This test asserted `run_direct` and `run_via_mcp` while calling itself
    // "every machine route", so the third leg was never run — the same
    // unasserted-route shape the gap it was written to close.
    //
    // The daemon runs the very `tool_brain_context` the MCP leg above proves
    // correct, so `total` is already on the wire; `BrainContextResult` has no
    // field for it, so `serde_json::from_value` dropped it and the renderer
    // re-derived `total` from the rows that SURVIVED the daemon's cut. That
    // makes `returned < total` structurally unreachable here — the answer
    // measured against itself always looks complete.
    let via_daemon = run_via_daemon(
        db,
        &["brain", "context", "mainA", "--json", "--token-budget", "1"],
    );
    assert!(
        via_daemon.status.success(),
        "{}",
        flatten_miette(&via_daemon.stderr)
    );
    let via_daemon = parse_stdout("brain context (daemon, token_budget 1)", &via_daemon);
    assert_bounded("daemon --token-budget 1", &via_daemon, true);
    assert_eq!(
        via_daemon.get("truncated_by").and_then(|v| v.as_str()),
        Some("token_budget"),
        "the daemon route must name the cap the direct and MCP routes name: {via_daemon}"
    );

    // The three routes must agree on how many rows MATCHED, not merely each be
    // self-consistent. Re-deriving `total` post-cut satisfies every
    // single-route invariant above while still disagreeing with the other two.
    assert_eq!(
        via_daemon["total"], mcp["total"],
        "daemon and MCP run the same tool over the same DB and must report the \
         same pre-cut total: daemon={via_daemon} mcp={mcp}"
    );

    // ── COUNTERWEIGHT: nothing cut, nothing claimed ──
    let roomy = run_direct(
        db,
        &[
            "brain",
            "context",
            "mainA",
            "--json",
            "--limit",
            "1000",
            "--token-budget",
            "16000",
        ],
    );
    assert!(roomy.status.success(), "{}", flatten_miette(&roomy.stderr));
    let roomy = parse_stdout("brain context (roomy)", &roomy);
    assert_bounded("direct roomy", &roomy, false);
    assert!(
        roomy
            .get("truncated_by")
            .is_none_or(serde_json::Value::is_null),
        "a complete answer must not blame a cap: {roomy}"
    );
    let mcp_roomy = run_via_mcp(
        db,
        "brain_context",
        serde_json::json!({ "seeds": ["mainA"], "token_budget": 16000 }),
    );
    assert_bounded("mcp roomy", &mcp_roomy, false);
    assert!(
        mcp_roomy
            .get("truncated_by")
            .is_none_or(serde_json::Value::is_null),
        "a complete answer must not blame a cap: {mcp_roomy}"
    );
    // The daemon leg needs its own counterweight: carrying an upstream `total`
    // through must not make an UNCUT answer claim it was cut.
    let daemon_roomy = run_via_daemon(
        db,
        &[
            "brain",
            "context",
            "mainA",
            "--json",
            "--limit",
            "1000",
            "--token-budget",
            "16000",
        ],
    );
    assert!(
        daemon_roomy.status.success(),
        "{}",
        flatten_miette(&daemon_roomy.stderr)
    );
    let daemon_roomy = parse_stdout("brain context (daemon, roomy)", &daemon_roomy);
    assert_bounded("daemon roomy", &daemon_roomy, false);
    assert!(
        daemon_roomy
            .get("truncated_by")
            .is_none_or(serde_json::Value::is_null),
        "a complete answer must not blame a cap: {daemon_roomy}"
    );
}

/// A fixture with more edge-bearing symbols than `generate_hub_summaries_bounded`'s
/// internal `HUB_COUNT` of 30, so that cap actually BITES.
///
/// `setup_fixture` indexes four `.js` files and produces ~8 edge-bearing
/// symbols, which is under every summary cap in the tree — so a cap-disclosure
/// test written against it passes VACUOUSLY with `truncated_by_cap: false` on
/// both sides. That trap is the reason this exists rather than a comment
/// saying the fixture is too small.
fn setup_hub_capped_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("db").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // A 40-link call chain: every function has at least one edge, so
    // `candidate_total` is 40 against a `HUB_COUNT` of 30 and the generator
    // drops exactly 10.
    const CHAIN: usize = 40;
    let mut body = String::new();
    for i in 0..CHAIN {
        if i + 1 < CHAIN {
            body.push_str(&format!(
                "export function fn_{i}(x) {{ return fn_{next}(x) + {i}; }}\n",
                next = i + 1
            ));
        } else {
            body.push_str(&format!(
                "export function fn_{i}(x) {{ return x + {i}; }}\n"
            ));
        }
    }
    write_repo_files(&repo_dir, &[("src/chain.js", body.as_str())]);
    create_db(&repo_dir, &db_path);

    Fixture {
        _dir: dir,
        db_path,
        repo_dir,
    }
}

/// nw-361. The cap is a property of the SET, not of the code path that
/// produced it. On a sidecar cache hit the generator does not run, so
/// `cap_dropped` stays 0 and a set that WAS capped when it was written reports
/// `truncated_by_cap: false` when it is read back.
///
/// Worse than a plain omission because it is correct on the COLD path, which
/// is the path anyone verifying it will use — and because the CLI is the
/// WRITER: `nestweaver summary --level hub` persists the already-capped set
/// that `get_summary` later reads back and calls complete.
///
/// TWO counterweights, both required:
///   - warm must EQUAL cold, not merely be non-false;
///   - a level with no generator cap must report false on both, or a fix that
///     flags unconditionally passes.
#[test]
fn a_cached_summary_still_reports_the_cap_that_produced_it() {
    let fixture = setup_hub_capped_fixture();
    let db = &fixture.db_path;

    // Cold read. `no_cache` bypasses the F16 RESPONSE cache — without it the
    // second call below replays this very payload byte for byte and the
    // sidecar is never consulted at all, which is how a cold/warm pair written
    // the obvious way passes while proving nothing. It does NOT stop the
    // generated set being written to the summary sidecar.
    let cold = run_via_mcp(
        db,
        "get_summary",
        serde_json::json!({ "level": "hub", "no_cache": true }),
    );
    assert_eq!(
        cold["cached"],
        serde_json::json!(false),
        "the first call must be a MISS or this test proves nothing: {cold}"
    );
    assert_eq!(
        cold["truncated_by_cap"],
        serde_json::json!(true),
        "the generator's HUB_COUNT must actually bite on this fixture, or every \
         assertion below passes vacuously: {cold}"
    );

    // Warm read: the same question, served from `<db>.summaries.json`.
    let warm = run_via_mcp(db, "get_summary", serde_json::json!({ "level": "hub" }));
    assert_eq!(
        warm["cached"],
        serde_json::json!(true),
        "the second call must HIT the sidecar or this test proves nothing: {warm}"
    );
    for field in ["truncated", "truncated_by_cap", "total", "total_available"] {
        assert_eq!(
            cold[field], warm[field],
            "`{field}` changed between a cold and a warm read of the SAME set, so \
             how much was dropped depends on whether the cache happened to be \
             warm\ncold: {cold}\nwarm: {warm}"
        );
    }

    // COUNTERWEIGHT: `file` level has no generator cap, so both reads must
    // report false — otherwise flagging unconditionally satisfies the above.
    let cold_file = run_via_mcp(
        db,
        "get_summary",
        serde_json::json!({ "level": "file", "no_cache": true }),
    );
    let warm_file = run_via_mcp(db, "get_summary", serde_json::json!({ "level": "file" }));
    for (label, payload) in [("cold", &cold_file), ("warm", &warm_file)] {
        assert_eq!(
            payload["truncated_by_cap"],
            serde_json::json!(false),
            "{label}: `file` has no generator cap; blaming one sends the caller \
             to `--target`, which cannot help: {payload}"
        );
    }
}

/// nw-361, the real-world sequence and the half the finding does not name:
/// the CLI is the WRITER. `Commands::Summary` never calls `load_summaries` —
/// it always regenerates, so its own `truncated_by_cap` is accurate — and it
/// persists the already-capped set that MCP then reads back. So the two routes
/// disagree about the SAME bytes on disk.
#[test]
fn the_cli_writes_a_capped_summary_set_that_mcp_must_still_call_capped() {
    let fixture = setup_hub_capped_fixture();
    let db = &fixture.db_path;

    let cli = run_direct(
        db,
        &["summary", "--level", "hub", "--json", "--token-budget", "0"],
    );
    assert!(cli.status.success(), "{}", flatten_miette(&cli.stderr));
    let cli = parse_stdout("summary (direct)", &cli);
    assert_eq!(
        cli["truncated_by_cap"],
        serde_json::json!(true),
        "the CLI regenerates and so knows the cap fired; if it does not, this \
         fixture is too small and the test below proves nothing: {cli}"
    );

    let mcp = run_via_mcp(db, "get_summary", serde_json::json!({ "level": "hub" }));
    assert_eq!(
        mcp["cached"],
        serde_json::json!(true),
        "the CLI must have written the sidecar MCP reads back, or the routes \
         are not looking at the same set: {mcp}"
    );
    assert_eq!(
        cli["truncated_by_cap"], mcp["truncated_by_cap"],
        "the CLI wrote this set and knows it was capped; MCP reads the same set \
         back and does not\ncli: {cli}\nmcp: {mcp}"
    );
    assert_eq!(
        cli["total"], mcp["total"],
        "and the population disagrees too, because `total_available` is built \
         from the same dropped count\ncli: {cli}\nmcp: {mcp}"
    );
}

/// nw-357. `impact`'s result-set cap is a property of the TRANSPORT: the
/// daemon route defaults `limit` to 50 from the `brain_impact` schema, and the
/// CLI had no `--limit` at all — it neither declared one nor sent one, so the
/// direct route capped nothing. `returned < total`, the documented way to
/// detect the cap, was therefore structurally impossible on the direct route,
/// and the two routes returned DIFFERENT ROW COUNTS for the same command.
///
/// That is worse than the field-meaning divergence it was filed as. It is
/// nw-259(b)'s shape verbatim — the bound is a property of the transport, not
/// of the contract — which also makes it an nw-217b instance.
///
/// The counterweight is the second half: a limit the result set FITS must
/// report `returned == total` on both routes, or a fix that always reports a
/// cap passes.
#[test]
fn impact_applies_the_same_result_set_cap_on_both_routes() {
    let fixture = setup_hub_capped_fixture();
    let db = &fixture.db_path;
    // The 40-link chain gives `fn_39` far more than one transitive dependent,
    // so a `--limit 1` genuinely cuts on a route that applies one.
    let args = &["impact", "fn_39", "--json", "--limit", "1", "--depth", "15"];

    let direct = run_direct(db, args);
    assert!(
        direct.status.success(),
        "impact (direct) failed:\n{}",
        flatten_miette(&direct.stderr)
    );
    let direct = parse_stdout("impact (direct)", &direct);
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = run_via_daemon(db, args);
    assert!(
        daemon.status.success(),
        "impact (daemon) failed:\n{}",
        flatten_miette(&daemon.stderr)
    );
    let daemon = parse_stdout("impact (daemon)", &daemon);

    assert_eq!(
        direct["returned"], daemon["returned"],
        "the same --limit returns a different number of rows depending on \
         whether a daemon is running\ndirect: {direct}\ndaemon: {daemon}"
    );
    assert_eq!(
        direct["total"], daemon["total"],
        "`total` means two things\ndirect: {direct}\ndaemon: {daemon}"
    );
    for (label, payload) in [("direct", &direct), ("daemon", &daemon)] {
        assert_eq!(
            payload["truncated"],
            serde_json::json!(true),
            "{label}: the cap must actually bite or this proves nothing: {payload}"
        );
        assert!(
            payload["returned"].as_u64().unwrap() < payload["total"].as_u64().unwrap(),
            "{label}: `returned < total` is the documented cap signal and it is \
             structurally unreachable here: {payload}"
        );
        // nw-357 step 2. `truncated` alone cannot say WHICH of the three caps
        // fired, and the three remedies are independent: raise `--depth`,
        // lower `--min-score`, raise `--limit`.
        assert_eq!(
            payload["truncated_by_limit"],
            serde_json::json!(true),
            "{label}: the result-set cap has no flag beside the depth and \
             threshold ones, so a caller reads `truncated` and raises the wrong \
             knob: {payload}"
        );
    }

    // COUNTERWEIGHT: a limit the set fits must report no cap on either route.
    let roomy = &[
        "impact", "fn_39", "--json", "--limit", "1000", "--depth", "15",
    ];
    let roomy_direct = parse_stdout("impact (direct, roomy)", &run_direct(db, roomy));
    let roomy_daemon = parse_stdout("impact (daemon, roomy)", &run_via_daemon(db, roomy));
    for (label, payload) in [("direct", &roomy_direct), ("daemon", &roomy_daemon)] {
        assert_eq!(
            payload["returned"], payload["total"],
            "{label}: nothing was capped: {payload}"
        );
        assert_eq!(
            payload["truncated_by_limit"],
            serde_json::json!(false),
            "{label}: a complete answer must not blame the limit: {payload}"
        );
    }
    assert_eq!(roomy_direct["returned"], roomy_daemon["returned"]);
    assert!(
        roomy_direct["returned"].as_u64().unwrap() > 1,
        "the roomy leg must return more than the capped leg, or the two halves \
         of this test are the same measurement: {roomy_direct}"
    );
}

/// nw-358. `stale_repos` is produced by two different functions reading two
/// different universes, so `hubs --json` answers differently depending on
/// whether a daemon happens to be running — in ORDER, and (when the sidecar is
/// incomplete) in CONTENT.
///
/// TWO CORRECTIONS to the finding, both load-bearing:
///   - NEITHER route sorts. It is `ResolverGenerations::repos`, a `BTreeMap`,
///     whose `.keys()` are lexicographic INCIDENTALLY, against
///     `GraphStore::list_repos`, which issues `MATCH (r:Repo) RETURN` with no
///     `ORDER BY`. No `.sort()` exists on either path.
///   - it does NOT need 43 repos and is NOT invisible to fixtures. It needs
///     TWO, inserted so the store's scan order is not lexicographic.
///
/// And a THIRD divergence the finding does not name: the daemon ALREADY ships
/// the exact answer (`attach_ranking_staleness`, computed from
/// `store.list_repos`) and the CLI discards it to recompute a weaker
/// sidecar-only one whose own docstring admits it under-approximates.
#[test]
fn stale_repos_is_the_same_list_on_every_route() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;
    let (mut expected_stale, mut expected_incomplete) = (Vec::new(), Vec::new());
    {
        let store = nestweaver_store::GraphStore::open_or_create(db).unwrap();
        let existing = store.list_repos(None).unwrap();
        assert_eq!(
            existing.len(),
            1,
            "fixture must have one actually indexed repo"
        );
        expected_stale.push(existing[0].uid.clone());
        // Reverse lexicographic insertion for both populations. The two
        // completed fixtures carry published source/eligibility evidence;
        // the other two independently exercise first-index and publication
        // debt, which must be excluded from stale_repos.
        for (uid, completed, debt) in [
            ("repo:zeta", true, false),
            ("repo:alpha", true, false),
            ("repo:unfinished-zeta", false, false),
            ("repo:unfinished-alpha", true, true),
        ] {
            store
                .insert_repo(&nestweaver_schema::Repo {
                    uid: uid.to_string(),
                    url: format!("file:///tmp/{uid}"),
                    indexed_sha: if completed {
                        "local".into()
                    } else {
                        String::new()
                    },
                    staleness_commits_behind: 0,
                    instance_id: "default".to_string(),
                    name: None,
                    root_path: None,
                })
                .unwrap();
            if completed {
                store
                    .insert_file(&nestweaver_schema::File {
                        uid: nestweaver_schema::file_uid(uid, "fixture.js"),
                        path: "fixture.js".to_owned(),
                        repo_uid: uid.to_owned(),
                        content_hash: "fixture".to_owned(),
                    })
                    .unwrap();
                store
                    .set_repo_index_policy(uid, "fixture-eligibility")
                    .unwrap();
            }
            if debt {
                store
                    .set_repo_publication_incomplete(uid, "fixture interrupted publication")
                    .unwrap();
            }
            if completed && !debt {
                expected_stale.push(uid.to_owned());
            } else {
                expected_incomplete.push(uid.to_owned());
            }
        }
    }
    expected_stale.sort_unstable();
    expected_incomplete.sort_unstable();
    assert_eq!(expected_stale.len(), 3);
    assert_eq!(expected_incomplete.len(), 2);
    // Without the generation sidecar, completed repos read generation 0;
    // the unfinished repos still carry their separate classification.
    let sidecar = nestweaver_engine::sidecar_path(
        db,
        nestweaver_engine::resolver_generation::RESOLVER_GENERATION_SIDECAR,
    );
    if sidecar.exists() {
        std::fs::remove_file(&sidecar).unwrap();
    }
    assert!(!sidecar.exists());
    let expected_stale = serde_json::json!(expected_stale);
    let expected_incomplete = serde_json::json!(expected_incomplete);
    let assert_rankings = |label: &str, payload: &serde_json::Value| {
        assert_eq!(payload["rankings_stale"], true, "{label}: {payload}");
        assert_eq!(payload["stale_repos"], expected_stale, "{label}: {payload}");
        assert_eq!(
            payload["incomplete_repos"], expected_incomplete,
            "{label}: {payload}"
        );
    };
    for (command, tool) in [("hubs", "hub_nodes"), ("bridges", "bridge_nodes")] {
        let args = &[command, "--json", "--top", "3"];
        let direct = parse_stdout(command, &run_direct(db, args));
        assert_rankings(command, &direct);
        let mcp = run_via_mcp(db, tool, serde_json::json!({ "top_n": 3 }));
        assert_rankings(tool, &mcp);
    }
    // The daemon holds the graph's writer lease, so exercise the direct
    // routes above before starting the daemon.
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    for (command, tool) in [("hubs", "hub_nodes"), ("bridges", "bridge_nodes")] {
        let args = &[command, "--json", "--top", "3"];
        let daemon = parse_stdout(command, &run_via_daemon(db, args));
        assert_rankings(command, &daemon);
        let mcp = run_via_mcp_daemon(db, tool, serde_json::json!({ "top_n": 3 }));
        assert_rankings(tool, &mcp);
    }
}

/// nw-475 (Task 5.2), owner decision Q7: a ranked read during a
/// brain-watcher-batch publication answers WITH DISCLOSURE
/// (`publication_in_progress`, `marker_age_s`, `in_flight_note_paths`) on
/// the daemon route exactly as it does on the direct route — the same
/// marker, read by two different processes, must not silently look clean to
/// one and disclosed to the other.
///
/// Goes through `nestweaver mcp` (see `run_via_mcp`/`run_via_mcp_daemon`),
/// NOT the `hubs` CLI verb: `hubs --json` decodes the MCP response into a
/// typed `Vec<HubNode>` before printing (`src/main.rs`), which drops any
/// field that struct does not declare — including every key this task
/// adds. A CLI-side follow-up to carry these keys through (or an
/// equivalent text-mode note) is tracked separately; this test pins the
/// layer that already agrees.
///
/// `db_path` is intentionally NEVER opened as a `GraphStore` by this test's
/// own process at the same time a route under test also holds it — each
/// leg's writer-authority holder (this test process for the direct leg, the
/// daemon itself for the daemon leg) is exactly what makes the SAME marker
/// file read as non-wedged for a different, legitimate reason on each route.
#[test]
fn daemon_ranked_read_during_watcher_publication_matches_direct() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;
    let marker_path = nestweaver_engine::sidecar_path(db, ".index-dirty");
    let note_paths = vec!["Alpha.md".to_string()];
    let write_watcher_batch_marker = || {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::write(
            &marker_path,
            nestweaver_store::index_publication::format_marker_payload_with_note_paths(
                std::process::id(),
                nanos,
                Some(nestweaver_store::index_publication::MARKER_REASON_WATCHER_BATCH),
                &note_paths,
            ),
        )
        .unwrap();
    };

    // ── DIRECT: this test process stands in for the watcher, holding the
    // canonical write lease so the marker reads as a live, non-wedged
    // watcher batch rather than an abandoned one. ──────────────────────────
    let writer_authority = nestweaver_store::acquire_db_write_lease(db).unwrap();
    write_watcher_batch_marker();
    let direct = run_via_mcp(db, "hub_nodes", serde_json::json!({}));
    assert_eq!(
        direct["publication_in_progress"],
        serde_json::json!(true),
        "direct route must serve with disclosure during a watcher-batch \
         publication, not fail closed: {direct}"
    );
    assert_eq!(
        direct["in_flight_note_paths"],
        serde_json::json!(note_paths)
    );
    drop(writer_authority);

    // ── DAEMON: the daemon is the sole writer for as long as it runs, so it
    // now holds the write lease instead — same marker file, different
    // legitimate holder. ────────────────────────────────────────────────────
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    write_watcher_batch_marker();
    let daemon = run_via_mcp_daemon(db, "hub_nodes", serde_json::json!({}));

    assert_eq!(
        daemon["publication_in_progress"], direct["publication_in_progress"],
        "one marker, two answers, selected by whether a daemon happens to be \
         running\ndirect: {direct}\ndaemon: {daemon}"
    );
    assert_eq!(
        daemon["marker_age_s"].is_number(),
        direct["marker_age_s"].is_number(),
        "both routes must disclose an age\ndirect: {direct}\ndaemon: {daemon}"
    );
    assert_eq!(
        daemon["in_flight_note_paths"], direct["in_flight_note_paths"],
        "both routes must name the same in-flight note paths\ndirect: {direct}\ndaemon: {daemon}"
    );
    assert_eq!(
        daemon["in_flight_note_paths_truncated"], direct["in_flight_note_paths_truncated"],
        "direct: {direct}\ndaemon: {daemon}"
    );
}

/// nw-365. Ranking staleness must be disclosed on ALL THREE routes, and this
/// test asserts all three in one body ON PURPOSE.
///
/// The defect it pins existed because two of the three were covered. `hubs
/// --json` (either route) carried `rankings_stale` / `stale_repos`, and
/// `--no-daemon` plain text got `warn_stale_resolver_rankings`. The DEFAULT
/// plain-text route — the one users actually run — emitted zero bytes on
/// stderr, because non-JSON hybrid output never reaches `print_ranking_json`
/// and its stderr counterpart tested the sidecar's PRESENCE rather than its
/// VALUE:
///
/// ```ignore
/// let sidecar = sidecar_path(db_path, RESOLVER_GENERATION_SIDECAR);
/// if sidecar.exists() { return; }
/// ```
///
/// That early return was correct for the only case that existed when it was
/// written — a pre-nw-103 graph with no sidecar at all. Bumping
/// `RESOLVER_GENERATION` 3 → 4 makes the sidecar EXIST and record a superseded
/// generation on every pre-existing database, so the early return now swallows
/// the common upgrade case rather than a rare one.
///
/// THE FIXTURE DOWNGRADES THE SIDECAR RATHER THAN DELETING IT, and that is the
/// whole point. `forget_resolver_generation`-style deletion exercises the case
/// the old code already caught, and would pass against the bug.
#[test]
fn stale_rankings_are_disclosed_on_all_three_routes_including_default_text() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    let recorded = downgrade_resolver_generation(db);
    assert!(
        recorded > 0,
        "the fixture must have recorded at least one repo, or every leg below \
         passes vacuously"
    );

    // Direct legs first: a running daemon holds the write lease.
    let direct_json = parse_stdout(
        "hubs --json (direct)",
        &run_direct(db, &["hubs", "--json", "--top", "3"]),
    );
    let direct_text = run_direct(db, &["hubs", "--top", "3"]);

    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon_json = parse_stdout(
        "hubs --json (daemon)",
        &run_via_daemon(db, &["hubs", "--json", "--top", "3"]),
    );
    let daemon_text = run_via_daemon(db, &["hubs", "--top", "3"]);

    // ── Route 1: `--json`, both legs. Already worked; asserted so a fix to
    // route 3 cannot silently cost route 1.
    for (label, payload) in [("direct", &direct_json), ("daemon", &daemon_json)] {
        assert_eq!(
            payload["rankings_stale"],
            serde_json::json!(true),
            "{label} --json: a sidecar recording a superseded generation is \
             stale: {payload}"
        );
        assert!(
            payload["stale_repos"]
                .as_array()
                .is_some_and(|repos| !repos.is_empty()),
            "{label} --json: the payload must name which repos to re-index: {payload}"
        );
    }

    // ── Routes 2 and 3: plain text, where the disclosure is stderr-only.
    for (label, output) in [
        ("--no-daemon text", &direct_text),
        ("default text", &daemon_text),
    ] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{label}: command failed: {stderr}");
        assert!(
            stderr.contains("indexed by an older resolver"),
            "{label}: the user is shown a confidently stale ranking and told \
             NOTHING. This is the route users actually run.\nstderr: {stderr:?}"
        );
        assert!(
            stderr.contains("nestweaver index --repo"),
            "{label}: a disclosure without the remedy leaves the user stuck: \
             {stderr:?}"
        );
    }

    // ── `bridges` is downstream of the same edges, on the same default route.
    let bridges_text = run_via_daemon(db, &["bridges", "--top", "3"]);
    let bridges_stderr = String::from_utf8_lossy(&bridges_text.stderr);
    assert!(
        bridges_stderr.contains("indexed by an older resolver"),
        "bridges (default text): fixing only `hubs` repeats the scoping error \
         this test exists for: {bridges_stderr:?}"
    );

    // ── And the count must be the daemon's OWN answer, not a client-side
    // re-derivation. `stale_repos` is the sole computation; the text route
    // must agree with the payload route on the same database.
    let stale_count = daemon_json["stale_repos"].as_array().unwrap().len();
    let daemon_stderr = String::from_utf8_lossy(&daemon_text.stderr);
    assert!(
        daemon_stderr.contains(&format!("{stale_count} repo")),
        "default text must report the same count the daemon put on its own \
         payload ({stale_count}), not a weaker client-side recount: \
         {daemon_stderr:?}"
    );
}

/// nw-370. `stale-check` is the command a user runs to answer "do I need to
/// re-index?", and it could not see the one thing 9.0.0 makes true of every
/// pre-existing database.
///
/// Its ladder was `missing` / `incomplete` / indexed-SHA-behind-`HEAD` — three
/// questions of the form "is the input newer than the index?". A
/// generation-stale repo answers `no` to all three: it sits exactly AT HEAD
/// with every file unchanged and every symbol present. Measured on a
/// generation-3 sidecar before this change, on all four legs below:
/// `Stale check: 1 repo(s), up to date`, `status: "ok"`, exit **0**.
///
/// THE FIXTURE DOWNGRADES THE SIDECAR RATHER THAN DELETING IT. Deleting it
/// produces a state the old code also called `ok`, so it would not have
/// distinguished the fix from the bug — but more importantly it is not the
/// upgrade case. After `RESOLVER_GENERATION` 3 → 4 the file is PRESENT and
/// well-formed with every entry behind, which is what a real user has.
///
/// ALL FOUR CLI LEGS PLUS MCP ARE ASSERTED IN ONE BODY, on purpose. The `hubs`
/// gap this file already pins (nw-365) existed because `--json` and
/// `--no-daemon` were covered and the default text route was not.
///
/// The last section EXECUTES the remedy this command prints. A disclosure
/// whose remedy does not clear the condition is worse than silence, and the
/// un-forced `nestweaver index --repo <path>` that shipped for two releases is
/// exactly that: incremental detection reports `0 modified` on a repo already
/// at HEAD and never rewrites the sidecar.
#[test]
fn stale_check_detects_a_generation_stale_graph_on_every_route() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    // COUNTERWEIGHT FIRST: a freshly indexed graph must be clean on this
    // ladder. Without it every assertion below passes against a command that
    // simply always says "re-index".
    let clean = run_direct(db, &["stale-check", "--json"]);
    let clean_json = parse_stdout("stale-check (clean)", &clean);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "a just-indexed graph must exit 0, or the fourth rung is a false alarm \
         rather than a detection: {clean_json}"
    );
    assert_eq!(
        clean_json["repos"][0]["status"],
        serde_json::json!("ok"),
        "{clean_json}"
    );
    assert_eq!(
        clean_json["repos"][0]["resolver_stale"],
        serde_json::json!(false),
        "{clean_json}"
    );

    let recorded = downgrade_resolver_generation(db);
    assert!(
        recorded > 0,
        "the fixture recorded no repo, so every leg below passes vacuously"
    );

    // ── Direct legs first: a running daemon holds the write lease.
    let direct_json_out = run_direct(db, &["stale-check", "--json"]);
    let direct_json = parse_stdout("stale-check --json (direct)", &direct_json_out);
    let direct_text = run_direct(db, &["stale-check"]);
    let mcp = run_via_mcp(db, "stale_check", serde_json::json!({}));

    // ── Daemon legs.
    let (daemon_json_out, daemon_text) = {
        let _guard = DaemonGuard::new(db);
        start_daemon(db);
        (
            run_via_daemon(db, &["stale-check", "--json"]),
            run_via_daemon(db, &["stale-check"]),
        )
    };
    stop_daemon(db);
    let daemon_json = parse_stdout("stale-check --json (daemon)", &daemon_json_out);

    // ── The payload contract, on all three payload-bearing routes.
    for (label, payload) in [
        ("direct --json", &direct_json),
        ("daemon --json", &daemon_json),
        ("mcp stale_check", &mcp),
    ] {
        let repo = &payload["repos"][0];
        assert_eq!(
            repo["status"],
            serde_json::json!("outdated_resolver"),
            "{label}: a repo at HEAD whose edges predate the running resolver is \
             not `ok` — that reading is what let the 9.0.0 migration pass a CI \
             gate: {payload}"
        );
        assert_eq!(
            repo["resolver_stale"],
            serde_json::json!(true),
            "{label}: the fact must survive independently of `status`, which a \
             concurrent git reason would otherwise mask: {payload}"
        );
        assert_eq!(
            repo["needs_reindex"],
            serde_json::json!(true),
            "{label}: `needs_reindex` is the documented actionable union and the \
             thing CI gates on: {payload}"
        );
        assert_eq!(
            payload["any_needs_reindex"],
            serde_json::json!(true),
            "{label}: {payload}"
        );
        assert!(
            payload["resolver_stale_repos"]
                .as_array()
                .is_some_and(|repos| !repos.is_empty()),
            "{label}: the payload must NAME what to re-index, not merely that \
             something needs it: {payload}"
        );
        // `is_stale` stays behind-HEAD and nothing else (nw-163). Widening it
        // here would re-create the self-contradictory row that fix removed:
        // this repo is exactly AT HEAD.
        assert_eq!(
            payload["any_stale"],
            serde_json::json!(false),
            "{label}: `is_stale` means BEHIND HEAD; this repo is at HEAD: {payload}"
        );
        assert_eq!(
            payload["stale_repos"],
            serde_json::json!([]),
            "{label}: `stale_repos` is the behind-HEAD subset on this tool and \
             must not be quietly repurposed — the same key means \
             generation-stale repo UIDs on `hub_nodes`: {payload}"
        );
    }

    // ── The exit code, on all four CLI legs. This is the CI contract.
    for (label, output) in [
        ("direct --json", &direct_json_out),
        ("direct text", &direct_text),
        ("daemon --json", &daemon_json_out),
        ("daemon text", &daemon_text),
    ] {
        assert_eq!(
            output.status.code(),
            Some(2),
            "{label}: generation staleness reuses EXIT_NEEDS_REINDEX so every \
             gate already written against `2` catches the migration for free. \
             Exiting 0 here is the whole defect.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    // ── The human rendering, on both text legs.
    for (label, output) in [("direct text", &direct_text), ("daemon text", &daemon_text)] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("NEEDS REINDEX"),
            "{label}: a banner reading `up to date` above exit 2 is the exact \
             dishonesty this command's contract exists to remove:\n{stdout}"
        );
        assert!(
            stdout.contains("OLD-RESOLVER"),
            "{label}: the row must say WHICH repo. `indexed=` and `HEAD=` are \
             equal on this row, so without a marker it reads as healthy:\n{stdout}"
        );
        assert!(
            stderr.contains("indexed by an older resolver"),
            "{label}: the marker alone does not say what is wrong:\n{stderr}"
        );
        assert!(
            stderr.contains("nestweaver index --repo <path> --force"),
            "{label}: `--force` is load-bearing — see the remedy execution \
             below:\n{stderr}"
        );
    }

    // ── EXECUTE THE REMEDY. Not "assert the string is present": run it.
    //
    // The un-forced form is run FIRST and asserted to change nothing, because
    // that is what shipped and a test that only ran `--force` would have
    // called the broken remedy correct.
    let repo_arg = fixture.repo_dir.display().to_string();
    let unforced = run_direct(db, &["index", "--repo", &repo_arg]);
    assert!(
        unforced.status.success(),
        "the un-forced index must SUCCEED — that is why it was mistaken for a \
         working remedy: {}",
        String::from_utf8_lossy(&unforced.stderr)
    );
    let after_unforced = run_direct(db, &["stale-check", "--json"]);
    assert_eq!(
        after_unforced.status.code(),
        Some(2),
        "`nestweaver index --repo <path>` is a no-op on a repo already at HEAD: \
         it reports `0 modified`, writes nothing, and leaves the sidecar on the \
         old generation. This is the remedy that shipped.\nstdout: {}",
        String::from_utf8_lossy(&after_unforced.stdout)
    );

    let forced = run_direct(db, &["index", "--repo", &repo_arg, "--force"]);
    assert!(
        forced.status.success(),
        "the printed remedy must RUN: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let after = run_direct(db, &["stale-check", "--json"]);
    let after_json = parse_stdout("stale-check (after remedy)", &after);
    assert_eq!(
        after.status.code(),
        Some(0),
        "the remedy this command prints must CLEAR the condition it reports, or \
         the user runs it, sees success, and re-reads the same warning \
         forever:\n{after_json}"
    );
    assert_eq!(
        after_json["repos"][0]["resolver_stale"],
        serde_json::json!(false),
        "{after_json}"
    );
    assert_eq!(
        after_json["resolver_stale_repos"],
        serde_json::json!([]),
        "{after_json}"
    );
}

/// nw-370. `repo-map` is the sharpest of the silent ranking surfaces:
/// `generate_repo_map` orders its entire output by `symbols_by_pagerank`, so on
/// a generation-stale graph the ORDER — which is the whole content of the
/// command — is computed over the edges an older resolver wrote. `hubs` at
/// least prints scores a reader can discount; this prints only a ranking.
///
/// It had both routes silent AND a `--json` branch that hand-rolled its own
/// struct, bypassing `print_json_payload`, so it carried no `_meta` either.
///
/// `ranking rank` and `summary --level hub` are asserted in the same body
/// because they are the same property on neighbouring surfaces: the first
/// prints a raw `base_pagerank` to eight decimal places, which reads as
/// authoritative, with no caveat at all; the second SELECTS which thirty
/// symbols to describe using the same degree/PageRank.
///
/// `summary --level file` uses resolver edges to infer imports, independently
/// of rankings. It should describe the import risk and omit ranking metadata.
///
/// The daemon leg is not decoration. Writing this test found a REAL second
/// defect: `attach_ranking_staleness` resolves the db path through the
/// `CURRENT_DB_PATH` THREAD-LOCAL, and the daemon's `repo_map_json` does its
/// work on a `spawn_blocking` worker where it was unset — so the daemon replied
/// `rankings_stale: false` on a generation-3 database while `hubs` on the SAME
/// daemon replied `true`. A direct-only test would have shipped that.
#[test]
fn repo_map_and_ranking_rank_disclose_stale_rankings_on_every_route() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    // COUNTERWEIGHT: a current graph must disclose NOTHING, on every leg. A
    // command that always warns has not detected anything.
    let clean_text = run_direct(db, &["repo-map"]);
    let clean_stderr = String::from_utf8_lossy(&clean_text.stderr);
    assert!(
        !clean_stderr.contains("older resolver"),
        "a freshly indexed graph must not be accused of staleness: {clean_stderr}"
    );
    let clean_json = parse_stdout(
        "repo-map --json (clean)",
        &run_direct(db, &["repo-map", "--json"]),
    );
    assert_eq!(
        clean_json["rankings_stale"],
        serde_json::json!(false),
        "{clean_json}"
    );

    let recorded = downgrade_resolver_generation(db);
    assert!(
        recorded > 0,
        "nothing recorded — every leg below is vacuous"
    );

    // ── Direct legs first: a running daemon holds the write lease.
    let direct_text = run_direct(db, &["repo-map"]);
    let direct_json = parse_stdout(
        "repo-map --json (direct)",
        &run_direct(db, &["repo-map", "--json"]),
    );
    let rank_text = run_direct(db, &["ranking", "rank", "mainA"]);
    let rank_json = parse_stdout(
        "ranking rank --json (direct)",
        &run_direct(db, &["ranking", "rank", "mainA", "--json"]),
    );

    let hub_text = run_direct(db, &["summary", "--level", "hub"]);
    let file_text = run_direct(db, &["summary", "--level", "file"]);
    let hub_json = parse_stdout(
        "summary --level hub --json (direct)",
        &run_direct(db, &["summary", "--level", "hub", "--json"]),
    );
    let file_json = parse_stdout(
        "summary --level file --json (direct)",
        &run_direct(db, &["summary", "--level", "file", "--json"]),
    );

    // ── Daemon legs.
    let (daemon_text, daemon_json_out, daemon_hub_text, daemon_file_text) = {
        let _guard = DaemonGuard::new(db);
        start_daemon(db);
        (
            run_via_daemon(db, &["repo-map"]),
            run_via_daemon(db, &["repo-map", "--json"]),
            run_via_daemon(db, &["summary", "--level", "hub"]),
            run_via_daemon(db, &["summary", "--level", "file"]),
        )
    };
    let daemon_json = parse_stdout("repo-map --json (daemon)", &daemon_json_out);

    // ── The payload contract. Both keys, always — an absent key cannot be read
    // as `false` (nw-308).
    for (label, payload) in [
        ("repo-map direct", &direct_json),
        ("repo-map daemon", &daemon_json),
        ("ranking rank direct", &rank_json),
        ("summary --level hub direct", &hub_json),
    ] {
        assert_eq!(
            payload["rankings_stale"],
            serde_json::json!(true),
            "{label}: an agent parsing stdout is the consumer most likely to ACT \
             on a stale ranking and the one least able to see a stderr \
             warning: {payload}"
        );
        assert!(
            payload["stale_repos"]
                .as_array()
                .is_some_and(|repos| !repos.is_empty()),
            "{label}: naming the repos is the difference between a caveat and a \
             remedy: {payload}"
        );
    }

    // `repo-map --json` hand-rolled its payload and so had no provenance at
    // all. Routing it through `print_json_payload` is what fixes that, and the
    // stamp is the observable proof it now does.
    for (label, payload) in [
        ("repo-map direct", &direct_json),
        ("repo-map daemon", &daemon_json),
    ] {
        assert!(
            payload.get("_meta").is_some(),
            "{label}: this branch bypassed `print_json_payload`, so it was the \
             one payload on either route with no `_meta`: {payload}"
        );
        assert!(
            payload["map"].as_str().is_some_and(|m| !m.is_empty()),
            "{label}: the map itself must survive the reshaping: {payload}"
        );
    }
    assert_eq!(
        direct_json["map"], daemon_json["map"],
        "the two routes must still return the same map"
    );

    // ── The stderr contract, on every plain-text leg. This is the route users
    // actually run, and the one nw-365 found uncovered on `hubs`.
    for (label, output) in [
        ("repo-map direct text", &direct_text),
        ("repo-map DAEMON text", &daemon_text),
        ("ranking rank direct text", &rank_text),
        ("summary --level hub direct text", &hub_text),
        ("summary --level hub DAEMON text", &daemon_hub_text),
    ] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{label}: command failed: {stderr}");
        assert!(
            stderr.contains("indexed by an older resolver"),
            "{label}: the user is shown a confidently stale ranking and told \
             NOTHING:\n{stderr}"
        );
        assert!(
            stderr.contains("nestweaver index --repo <path> --force"),
            "{label}: a disclosure without a WORKING remedy leaves the user \
             stuck — plain `index` is a no-op on a repo already at \
             HEAD:\n{stderr}"
        );
    }

    // `file` summaries disclose edge compatibility separately from ranking
    // accuracy, even on the same resolver-stale graph.
    assert!(
        file_json.get("rankings_stale").is_none(),
        "summary --level file is not ranking-derived; claiming its output is \
         stale is a new false statement, not a fixed omission: {file_json}"
    );
    assert!(
        file_json
            .pointer("/_meta/index_compatibility/resolver_incompatible_repos")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|repos| !repos.is_empty()),
        "file summary JSON must disclose incompatible resolver edges: {file_json}"
    );
    for (label, output) in [
        ("summary --level file direct text", &file_text),
        ("summary --level file DAEMON text", &daemon_file_text),
    ] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{label}: {stderr}");
        assert!(
            stderr.contains("file summaries may omit or misattribute imports")
                && stderr.contains("nestweaver index --repo <path> --force"),
            "{label}: {stderr}"
        );
        assert!(!stderr.contains("rankings"), "{label}: {stderr}");
    }
}

/// nw-397 LEG 3. `repo-map --json` computed `truncated`/`files_returned`/
/// `files_total` in `generate_repo_map_bounded` and had a place to put them in
/// `print_repo_map_json`, yet a genuinely truncated run through a LIVE DAEMON
/// (the default: a bare `repo-map --json` autostarts one) came back with
/// exactly `['_meta','map','rankings_stale','stale_repos','token_count']` —
/// no `truncated`, no `files_returned`, no `files_total`. The struct-level
/// counterpart (`a_budget_cut_repo_map_discloses_truncation` in
/// `nestweaver-engine/src/query.rs`) called `generate_repo_map_bounded`
/// directly and always passed, which is exactly why it never caught this: the
/// value was computed and then dropped one layer up, in the daemon's own
/// `repo_map_json` RPC handler (`nestweaver-daemon/src/server.rs`), which
/// calls the bare `generate_repo_map` (a `String`, no counts) and never
/// attaches the three keys to its reply. The CLI's `Commands::RepoMap` arm
/// then read `value.get("truncated")` etc. off that reply and got `None`
/// every time, indistinguishable on the wire from "the route cannot say".
///
/// Asserted on the ACTUAL COMMAND OUTPUT of the daemon route (`run_via_daemon`
/// spawns a real `nestweaver` process against a real running daemon), not on
/// `RepoMap`/`generate_repo_map_bounded` directly — three prior defects in
/// this sweep passed a struct-level test while the user-facing seam stayed
/// broken, and this is the same shape of bug.
#[test]
fn repo_map_json_discloses_truncation_through_a_live_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("db").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Two files, mirroring the struct-level fixture exactly (same file
    // contents, same budgets: 20 cuts, 16000 does not) so the two tests can
    // be compared line for line if this one ever regresses again.
    write_repo_files(
        &repo_dir,
        &[
            (
                "main.js",
                "function greet(name) { return hello(name); }\n\
                 function hello(name) { return name; }\n",
            ),
            ("utils.js", "function formatDate(date) { return date; }\n"),
        ],
    );
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // ── Genuinely truncated: budget 20 fits only the first file's header,
    // the same number the struct-level test pins as a cut over this fixture
    // shape.
    let cut_output = run_via_daemon(&db_path, &["repo-map", "--token-budget", "20", "--json"]);
    assert!(
        cut_output.status.success(),
        "repo-map --json (daemon, cut) failed: {}",
        String::from_utf8_lossy(&cut_output.stderr)
    );
    let cut = parse_stdout("repo-map --json (daemon, cut)", &cut_output);
    assert_eq!(
        cut.get("truncated"),
        Some(&serde_json::json!(true)),
        "a 20-token budget over two files must disclose the cut on the DAEMON \
         route, not just the direct one: {cut}"
    );
    let files_returned = cut["files_returned"]
        .as_u64()
        .unwrap_or_else(|| panic!("files_returned missing from {cut}"));
    let files_total = cut["files_total"]
        .as_u64()
        .unwrap_or_else(|| panic!("files_total missing from {cut}"));
    assert!(
        files_returned < files_total,
        "files_returned ({files_returned}) must be less than files_total \
         ({files_total}) when truncated: {cut}"
    );
    assert_eq!(files_total, 2, "the fixture has exactly two files: {cut}");

    // ── COUNTERWEIGHT: the same fixture, same daemon, a budget generous
    // enough to fit both files whole. `truncated` must flip to `false` and
    // the counts must be equal — proving the assertions above depend on the
    // budget genuinely cutting the map, not on some fixed shape of this
    // daemon's reply.
    let whole_output = run_via_daemon(&db_path, &["repo-map", "--token-budget", "16000", "--json"]);
    assert!(
        whole_output.status.success(),
        "repo-map --json (daemon, whole) failed: {}",
        String::from_utf8_lossy(&whole_output.stderr)
    );
    let whole = parse_stdout("repo-map --json (daemon, whole)", &whole_output);
    assert_eq!(
        whole.get("truncated"),
        Some(&serde_json::json!(false)),
        "a 16000-token budget must fit this two-file fixture whole, on the \
         daemon route: {whole}"
    );
    assert_eq!(
        whole["files_returned"], whole["files_total"],
        "files_returned must equal files_total when untruncated: {whole}"
    );
    assert_eq!(whole["files_total"], serde_json::json!(2), "{whole}");
}

/// nw-372. `dead-code` REFUSES on a resolver-generation-stale graph — every
/// route, exit `2` — where every other generation-aware surface discloses and
/// prints anyway.
///
/// The difference is what the output IS. `hubs`, `bridges`, `repo-map` and
/// `ranking rank` return an ORDER, and a reader told the order is suspect can
/// discount it. `dead-code` returns a list of symbols to DELETE, computed by a
/// reachability BFS walking FORWARD from entry points, so a MISSING edge can
/// only ever fail to reach a live symbol. The error is one-directional and it
/// points at deleting live code — and on a pre-generation-4 graph the missing
/// edges are not marginal: C/C++ `MEMBER_OF` and C++ `IMPORTS` edges are
/// absent ENTIRELY. Refusing costs one error message; printing costs a
/// deletion the tool's output cannot undo, from a tool that measures 0/15
/// top-15 precision on Rust with a CURRENT graph. A warning above a deletion
/// list is also a pattern that has already failed here: the docs audit found a
/// shipped skill telling agents unreachable code "may be safe to remove
/// instead of fix".
///
/// THE CONTROL IS LOAD-BEARING and runs on all five routes before the
/// downgrade. Without it every assertion below is satisfied by a `dead-code`
/// that refuses unconditionally, which is a blanket outage wearing the
/// signature of a detection.
///
/// THE FIXTURE DOWNGRADES THE SIDECAR RATHER THAN DELETING IT. A deleted
/// sidecar reads as generation 0, which the pre-existing code already treated
/// as stale, so it would pass against the bug. The upgrade case is a file that
/// is PRESENT, well-formed, and behind — which is what every user has after
/// `RESOLVER_GENERATION` 3 → 4.
///
/// The daemon legs run in ONE session that straddles the downgrade, so the
/// same live daemon answers "here is your list" and then "no". That also pins
/// the response cache: `maybe_cached` keys on `graph_generation` and file
/// content hashes, and the sidecar is NEITHER, so before
/// `resolver_generation_cache_salt` the daemon and the MCP server both served
/// the pre-downgrade deletion list straight out of cache and the refusal never
/// ran. Measured on a build with the salt removed: `refused` absent,
/// `unreachable_count: 5`, on the downgraded database.
///
/// The last section EXECUTES the remedy the refusal prints, un-forced form
/// first — the same discipline nw-370 established, because a test that only
/// ran `--force` would call a broken remedy correct.
#[test]
fn dead_code_refuses_to_list_on_a_generation_stale_graph_on_every_route() {
    let fixture = setup_fixture();
    let db = &fixture.db_path;

    // ── CONTROL, at generation 4: every route must still produce a LIST.
    let clean_text = run_direct(db, &["dead-code"]);
    let clean_json_out = run_direct(db, &["dead-code", "--json"]);
    let clean_json = parse_stdout("dead-code --json (clean)", &clean_json_out);
    let clean_mcp = run_via_mcp(db, "dead_code", serde_json::json!({}));

    // ── Daemon legs, in one session that straddles the downgrade.
    let (clean_daemon_text, clean_daemon_json_out, stale_daemon_text, stale_daemon_json_out) = {
        let _guard = DaemonGuard::new(db);
        start_daemon(db);
        let clean_daemon_text = run_via_daemon(db, &["dead-code"]);
        let clean_daemon_json_out = run_via_daemon(db, &["dead-code", "--json"]);

        let recorded = downgrade_resolver_generation(db);
        assert!(
            recorded > 0,
            "the fixture recorded no repo, so every leg below passes vacuously"
        );

        (
            clean_daemon_text,
            clean_daemon_json_out,
            run_via_daemon(db, &["dead-code"]),
            run_via_daemon(db, &["dead-code", "--json"]),
        )
    };
    stop_daemon(db);

    // ── Direct and MCP legs, now that the write lease is free.
    let stale_text = run_direct(db, &["dead-code"]);
    let stale_json_out = run_direct(db, &["dead-code", "--json"]);
    let stale_json = parse_stdout("dead-code --json (direct, stale)", &stale_json_out);
    let stale_daemon_json =
        parse_stdout("dead-code --json (daemon, stale)", &stale_daemon_json_out);
    let stale_mcp = run_via_mcp(db, "dead_code", serde_json::json!({}));

    // ── The control's contract, on all five routes.
    for (label, output) in [
        ("direct text", &clean_text),
        ("direct --json", &clean_json_out),
        ("daemon text", &clean_daemon_text),
        ("daemon --json", &clean_daemon_json_out),
    ] {
        assert_eq!(
            output.status.code(),
            Some(0),
            "{label} (clean): a current graph must still ANSWER. Without this leg \
             every refusal assertion below is satisfied by a command that always \
             refuses.\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for (label, payload) in [
        ("direct --json", &clean_json),
        ("mcp dead_code", &clean_mcp),
    ] {
        assert!(
            payload.get("refused").is_none(),
            "{label} (clean): {payload}"
        );
        assert!(
            payload["unreachable_symbols"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{label} (clean): the control must carry real rows, or 'the list \
             disappeared' is indistinguishable from 'the fixture had none': {payload}"
        );
    }
    assert!(
        String::from_utf8_lossy(&clean_text.stdout).contains("Review candidates only"),
        "direct text (clean): {}",
        String::from_utf8_lossy(&clean_text.stdout)
    );

    // ── THE EXIT CODE, on all four CLI legs. This is the CI contract and the
    // break: 8.x returned 0 here.
    for (label, output) in [
        ("direct text", &stale_text),
        ("direct --json", &stale_json_out),
        ("daemon text", &stale_daemon_text),
        ("daemon --json", &stale_daemon_json_out),
    ] {
        assert_eq!(
            output.status.code(),
            Some(2),
            "{label}: a generation-stale graph must exit EXIT_NEEDS_REINDEX (2), \
             reusing the code `stale-check` already uses so every gate written \
             against `2` catches this for free.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    // ── NO LIST. Not a shorter list, not an empty one: none.
    for (label, payload) in [
        ("direct --json", &stale_json),
        ("daemon --json", &stale_daemon_json),
        ("mcp dead_code", &stale_mcp),
    ] {
        assert_eq!(
            payload["refused"],
            serde_json::json!(true),
            "{label}: a machine caller must be told it was REFUSED. A silently \
             empty list reads as 'nothing is dead', which is the opposite of \
             what happened: {payload}"
        );
        assert_eq!(
            payload["reason"],
            serde_json::json!("outdated_resolver"),
            "{label}: the cause must be machine-readable, and in the SAME \
             vocabulary `stale-check` uses for the same condition: {payload}"
        );
        assert!(
            payload.get("unreachable_symbols").is_none(),
            "{label}: the deletion list must be ABSENT, not empty — an empty \
             array is a claim, and it is the wrong one: {payload}"
        );
        assert_eq!(
            payload["needs_reindex"],
            serde_json::json!(true),
            "{label}: {payload}"
        );
        assert!(
            payload["resolver_stale_repos"]
                .as_array()
                .is_some_and(|repos| !repos.is_empty()),
            "{label}: the refusal must NAME what to re-index: {payload}"
        );
        let command = payload["remedies"][0]["command"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: no remedy command: {payload}"));
        assert!(
            command.starts_with("nestweaver index --repo=")
                && command.ends_with(" --force")
                && !command.contains("<path>"),
            "{label}: the remedy must name the REAL path, not the `<path>` \
             template — it is executed below: {command}"
        );
    }
    assert_eq!(
        stale_json["remedies"], stale_daemon_json["remedies"],
        "the direct and daemon routes must name the same repos and the same \
         commands; the daemon route PRINTS what the tool computed rather than \
         re-deriving it"
    );

    // ── The human rendering. stdout carries nothing that reads as a result.
    for (label, output) in [
        ("direct text", &stale_text),
        ("daemon text", &stale_daemon_text),
    ] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.trim().is_empty(),
            "{label}: a refusal that still prints rows is a warning, and a \
             warning above a deletion list is the pattern this change \
             replaces:\n{stdout}"
        );
        assert!(
            stderr.contains("list of symbols to DELETE"),
            "{label}: the refusal must say WHY it is a refusal and not a \
             caveat:\n{stderr}"
        );
        assert!(
            stderr.contains("indexed by an older resolver"),
            "{label}: the shared renderer's sentence must survive, so every \
             surface says the same thing about the same condition:\n{stderr}"
        );
        assert!(
            stderr.contains("--force"),
            "{label}: `--force` is load-bearing — plain `index` is a no-op on a \
             repo already at HEAD, as the section below measures:\n{stderr}"
        );
    }

    // ── EXECUTE THE REMEDY THE REFUSAL PRINTED. Un-forced first.
    let remedy_path = stale_json["remedies"][0]["path"]
        .as_str()
        .expect("the refusal must carry a local path for this fixture")
        .to_string();
    assert_eq!(
        stale_json["remedies"][0]["command"],
        serde_json::json!(nestweaver_engine::resolver_generation::index_force_command(
            &remedy_path,
            Some(db.as_path())
        )),
        "the printed command must name the diagnosed database and be exactly the one \
         executed here"
    );

    let unforced = run_direct(db, &["index", "--repo", &remedy_path]);
    assert!(
        unforced.status.success(),
        "the un-forced index must SUCCEED — that is precisely why it was \
         mistaken for a working remedy: {}",
        String::from_utf8_lossy(&unforced.stderr)
    );
    assert_eq!(
        run_direct(db, &["dead-code"]).status.code(),
        Some(2),
        "`nestweaver index --repo <path>` is a no-op on a repo already at HEAD: \
         it writes nothing and leaves the sidecar on the old generation. If the \
         refusal printed THAT, the user would run it, see success, and be \
         refused again."
    );

    let forced = run_direct(db, &["index", "--repo", &remedy_path, "--force"]);
    assert!(
        forced.status.success(),
        "the printed remedy must RUN: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let after = run_direct(db, &["dead-code", "--json"]);
    let after_json = parse_stdout("dead-code --json (after remedy)", &after);
    assert_eq!(
        after.status.code(),
        Some(0),
        "the remedy must CLEAR the condition, or the refusal is a dead end:\n{after_json}"
    );
    assert!(
        after_json.get("refused").is_none()
            && after_json["unreachable_symbols"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
        "the list must come BACK after the remedy: {after_json}"
    );
    let after_mcp = run_via_mcp(db, "dead_code", serde_json::json!({}));
    assert!(
        after_mcp.get("refused").is_none(),
        "MCP must also stop refusing once the graph is current — and its \
         response cache must not replay the refusal it stored a moment ago: \
         {after_mcp}"
    );
}

/// Rewrite the generation sidecar so every recorded repo reads as the
/// PREVIOUS generation, and return how many repos were downgraded.
///
/// This is how the upgrade case actually looks on a user's machine after
/// `RESOLVER_GENERATION` is bumped: the file is present and well-formed, and
/// every entry in it is behind. Removing the file instead produces a different
/// state that the pre-fix code already handled, which is why the existing
/// coverage did not catch this.
fn downgrade_resolver_generation(db: &Path) -> usize {
    let path = nestweaver_engine::sidecar_path(
        db,
        nestweaver_engine::resolver_generation::RESOLVER_GENERATION_SIDECAR,
    );
    let mut generations = nestweaver_engine::resolver_generation::load(db);
    assert!(
        !generations.repos.is_empty(),
        "the fixture indexed nothing, so there is no sidecar to downgrade: {}",
        path.display()
    );
    let stale = nestweaver_engine::resolver_generation::RESOLVER_GENERATION - 1;
    for generation in generations.repos.values_mut() {
        *generation = stale;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&generations).unwrap()).unwrap();
    generations.repos.len()
}

// ─── nw-218: the three-route VALUE comparator ────────────────────────────────

/// Compare the VALUES of named fields across all three routes.
///
/// `assert_same_key_sets` answers "can this route SEE the field", which is the
/// nw-217(a) question, and both containment tables in this file compare key
/// PATHS in ONE direction (CLI subset of MCP). That is exactly right for the
/// defect they were built for and it cannot express this cluster's: a field
/// present on every route whose VALUE differs. nw-316 (`more_available`
/// differing by route) and nw-358 (`stale_repos` differing by route) are both
/// instances, and neither was assertable here before.
///
/// `legitimate` names the fields ALLOWED to differ, WITH the reason, in code.
/// Two reasons for that: a suite that goes red for a known-benign reason stops
/// being read, and — more importantly — a difference that is written down can
/// be RE-EXAMINED when it turns out to be the defect. nw-316's residual may BE
/// `semantic_applied`, which this list currently excuses; keeping the excuse in
/// prose on a ticket is how it stayed unexamined for two rounds.
fn assert_routes_agree_on(
    command: &str,
    fields: &[&str],
    legitimate: &[(&str, &str)],
    direct: &serde_json::Value,
    daemon: &serde_json::Value,
    mcp: &serde_json::Value,
) {
    for field in fields {
        if let Some((_, reason)) = legitimate.iter().find(|(name, _)| name == field) {
            // Not asserted — but RECORDED, so a run's log says what was
            // excused and why rather than silently omitting it.
            println!(
                "{command}: `{field}` excused: {reason}\n  direct={} daemon={} mcp={}",
                direct[*field], daemon[*field], mcp[*field]
            );
            continue;
        }
        assert_eq!(
            direct[*field], daemon[*field],
            "{command}: `{field}` differs between the DIRECT and DAEMON routes, so \
             the answer depends on whether a daemon happens to be \
             running\ndirect: {direct}\ndaemon: {daemon}"
        );
        assert_eq!(
            direct[*field], mcp[*field],
            "{command}: `{field}` differs between the CLI and the MCP tool it is \
             supposed to mirror\ncli: {direct}\nmcp: {mcp}"
        );
    }
}

/// nw-316 / nw-218. `project-context` answered from THREE routes, with every
/// field the experiment specified recorded rather than sampled.
///
/// The residual has TWO ambient inputs, not one:
///   1. the instance config (six ranking parameters read from
///      `current_instance_config()`), which is the CLI's `--config` on the
///      direct route and the DAEMON's boot config on the other two;
///   2. the embedding model — the direct route passes `None` and the daemon
///      passes its warm model — which changes which retrieval LEGS ran at all
///      and is therefore a bigger lever on the result set than the config.
///
/// The restored `parity_project_context_direct_vs_daemon` excuses
/// `semantic_applied` as a benign difference while asserting that
/// `more_available` — which moves when the semantic leg moves — must agree.
/// If input 2 is the residual, that pair of claims cannot both hold. This test
/// exists to make that visible in code rather than in a ticket.
#[test]
fn project_context_answers_the_same_on_all_three_routes() {
    let fixture = setup_project_fixture();
    let db = &fixture.db_path;
    let args = &["project-context", "demo", "--json", "--token-budget", "400"];

    let direct = parse_stdout("project-context (direct)", &run_direct(db, args));
    let mcp = run_via_mcp(
        db,
        "project_context",
        // The SAME arguments the CLI sends. `response_format` defaults to
        // "concise" on the CLI and "detailed" in the schema, so omitting it
        // here would manufacture a difference that has nothing to do with the
        // two ambient inputs under test.
        serde_json::json!({
            "project": "demo",
            "token_budget": 400,
            "response_format": "concise",
        }),
    );
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = parse_stdout("project-context (daemon)", &run_via_daemon(db, args));

    // The full record the experiment asks for, printed on every run so a
    // failure is diagnosable without re-running it.
    println!("nw-316 record\n  direct: {direct}\n  daemon: {daemon}\n  mcp:    {mcp}");

    assert_routes_agree_on(
        "project-context",
        &[
            "truncated",
            "more_available",
            "seed_tokens_charged",
            "seeds_expanded",
            "tokens_used",
            "budget_exceeded",
            "semantic_applied",
            "degraded_components",
        ],
        &[
            // The ONLY two entries, and both are on notice. `tools.rs` reads
            // the embedding model from whoever dispatched, so the direct route
            // has none; that is nw-120's declined tradeoff, not a fact about
            // the project. If it ever differs while `more_available` also
            // differs, this list is wrong and nw-316's option (ii) or (iii) is
            // the fix — not a wider exclusion list.
            (
                "semantic_applied",
                "the direct route passes `embed_model: None` (main.rs) and the daemon                  passes its warm model (server.rs) — nw-120's declined tradeoff",
            ),
            (
                "degraded_components",
                "derived from `semantic_applied`; excusing one and asserting the other                  would be incoherent",
            ),
        ],
        &direct,
        &daemon,
        &mcp,
    );
}

/// nw-218 step 2, row 3 (nw-357). `impact`'s counts are now comparable across
/// all THREE routes, which they could not be before `--limit` existed: the
/// direct route capped nothing, so `total` and `returned` were the same
/// number there and a different pair everywhere else.
///
/// Deliberately NOT a row in `no_cli_command_discloses_more_than_its_mcp_twin`:
/// that table compares key PATHS, and `impact`'s two envelopes name the same
/// list `nodes` and `impact_nodes` and the same subject `symbol` and `target`.
/// Adding it there would go red for a naming divergence that has nothing to do
/// with this item, and a `KNOWN_GAPS` entry to silence it would be a promise
/// nobody made. The VALUES are what nw-357 is about, so this is the table it
/// belongs in.
#[test]
fn impact_counts_agree_across_all_three_routes() {
    let fixture = setup_hub_capped_fixture();
    let db = &fixture.db_path;
    let args = &["impact", "fn_39", "--json", "--limit", "5", "--depth", "15"];

    let direct = parse_stdout("impact (direct)", &run_direct(db, args));
    let mcp = run_via_mcp(
        db,
        "brain_impact",
        serde_json::json!({ "symbol": "fn_39", "limit": 5, "depth": 15 }),
    );
    let _guard = DaemonGuard::new(db);
    start_daemon(db);
    let daemon = parse_stdout("impact (daemon)", &run_via_daemon(db, args));

    println!("nw-357 record\n  direct: {direct}\n  daemon: {daemon}\n  mcp:    {mcp}");

    assert_routes_agree_on(
        "impact",
        &[
            "total",
            "returned",
            "truncated",
            "truncated_by_limit",
            "truncated_by_depth",
            "truncated_by_threshold",
        ],
        // EMPTY. There is no legitimate reason for any of these six to differ:
        // they are counts of the same traversal under the same three caps.
        &[],
        &direct,
        &daemon,
        &mcp,
    );
    assert_eq!(
        direct["truncated_by_limit"],
        serde_json::json!(true),
        "the cap must bite or the agreement above is vacuous: {direct}"
    );
}

/// Two exact `ping` symbols (JS + Python) plus substring `ping2`.
///
/// The name-lookup contract is unique / ambiguous / not_found. `read-symbols`
/// and `impact` already refuse this fixture with exit 3; `flow-trace` and
/// `cross-repo-contracts` used to pick one silently, and `context` used to
/// union every substring match.
fn setup_ambiguous_ping_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let js = dir.path().join("js-ping");
    let py = dir.path().join("py-ping");
    let db_path = dir.path().join("db").join("ping.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    write_repo_files(
        &js,
        &[(
            "src/lib.js",
            "export function ping() { return 1; }\n\
             export function ping2() { return 2; }\n",
        )],
    );
    write_repo_files(
        &py,
        &[(
            "src/lib.py",
            "def ping():\n    return 1\n\ndef ping2():\n    return 2\n",
        )],
    );

    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &js.display().to_string(),
            "--name",
            "js-ping",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &py.display().to_string(),
            "--name",
            "py-ping",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    Fixture {
        _dir: dir,
        db_path,
        repo_dir: js,
    }
}

fn assert_ambiguous_name_exit(output: &Output, command: &str) {
    assert_eq!(
        output.status.code(),
        Some(3),
        "{command} must exit 3 for an ambiguous exact name, not silently pick a language; \
         stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.to_lowercase().contains("ambiguous")
            || stdout.contains("candidate_uids")
            || stdout.contains("candidates"),
        "{command} must list candidates, not a chosen tree: {combined}"
    );
    assert!(
        !stdout.contains("\"root\"") || stdout.contains("\"status\""),
        "{command} must not return a silent flow-trace tree for 'ping': {stdout}"
    );
}

#[test]
fn ambiguous_ping_is_exit_3_for_flow_trace_and_cross_repo_contracts() {
    let fixture = setup_ambiguous_ping_fixture();

    let impact = run_direct(&fixture.db_path, &["impact", "ping", "--json"]);
    assert_eq!(
        impact.status.code(),
        Some(3),
        "fixture must be an ambiguous `ping` the way impact already classifies it; \
         stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&impact.stdout),
        String::from_utf8_lossy(&impact.stderr)
    );

    for args in [
        ["flow-trace", "ping", "--json"].as_slice(),
        ["cross-repo-contracts", "ping", "--json"].as_slice(),
    ] {
        let direct = run_direct(&fixture.db_path, args);
        assert_ambiguous_name_exit(&direct, args[0]);
    }

    let _guard = DaemonGuard::new(&fixture.db_path);
    start_daemon(&fixture.db_path);
    for args in [
        ["flow-trace", "ping", "--json"].as_slice(),
        ["cross-repo-contracts", "ping", "--json"].as_slice(),
    ] {
        let daemon = run_via_daemon(&fixture.db_path, args);
        assert_ambiguous_name_exit(&daemon, &format!("{} (daemon)", args[0]));
    }

    for (tool, arguments) in [
        ("flow_trace", serde_json::json!({ "symbol": "ping" })),
        (
            "cross_repo_contracts",
            serde_json::json!({ "name": "ping" }),
        ),
    ] {
        let payload = run_via_mcp(&fixture.db_path, tool, arguments);
        assert_eq!(
            payload["status"].as_str(),
            Some("ambiguous"),
            "{tool} MCP must refuse an ambiguous name instead of picking one: {payload}"
        );
        let uids = payload
            .get("candidate_uids")
            .or_else(|| payload.get("candidates"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            uids.len() >= 2,
            "{tool} MCP must list both language candidates: {payload}"
        );
    }
}

#[test]
fn context_ping_exits_3_when_exact_ping_is_ambiguous() {
    let fixture = setup_ambiguous_ping_fixture();
    let output = run_direct(&fixture.db_path, &["context", "ping", "--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "context ping must refuse an ambiguous exact name (exit 3), not union every ping; \
         stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let combined = format!("{stdout}\n{stderr}").to_lowercase();
    assert!(
        combined.contains("ambiguous") || stdout.contains("candidate_uids"),
        "exit 3 must be the ambiguous-name refusal: stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn flow_trace_repo_uniquely_pins_one_ping() {
    let fixture = setup_ambiguous_ping_fixture();

    let unique = run_direct(
        &fixture.db_path,
        &["flow-trace", "ping", "--repo", "py-ping", "--json"],
    );
    assert_eq!(
        unique.status.code(),
        Some(0),
        "flow-trace --repo py-ping must uniquely pin the Python ping; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&unique.stdout),
        String::from_utf8_lossy(&unique.stderr)
    );
    let value: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&unique.stdout))
        .unwrap_or_else(|_| {
            panic!(
                "flow-trace --json: {}",
                String::from_utf8_lossy(&unique.stdout)
            )
        });
    assert_ne!(
        value["status"].as_str(),
        Some("ambiguous"),
        "unique --repo must not still be ambiguous: {value}"
    );
    let root = value["root_uid"].as_str().unwrap_or_default();
    assert!(
        !root.is_empty(),
        "unique pin must return a single flow-trace root: {value}"
    );
    let rendered = value.to_string();
    assert!(
        rendered.contains("lib.py") || rendered.contains("py-ping") || root.contains("py"),
        "pinned root must be the Python ping, not JS; {value}"
    );

    let still = run_direct(
        &fixture.db_path,
        &["flow-trace", "ping", "--repo", "ping", "--json"],
    );
    assert_ambiguous_name_exit(&still, "flow-trace --repo ping");

    // Remaining limitation: `cross-repo-contracts --repo` is also a ROW filter
    // on the other symbol. Unique name pin must not become not-found; an empty
    // contract list at exit 0 is the dual-purpose flag, not a silent miss.
    let contracts = run_direct(
        &fixture.db_path,
        &[
            "cross-repo-contracts",
            "ping",
            "--repo",
            "py-ping",
            "--json",
        ],
    );
    assert_ne!(
        contracts.status.code(),
        Some(2),
        "unique --repo pin must not report the Python ping as not found; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&contracts.stdout),
        String::from_utf8_lossy(&contracts.stderr)
    );
    if contracts.status.code() == Some(0) {
        let payload: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&contracts.stdout)).unwrap_or_default();
        assert_ne!(
            payload["status"].as_str(),
            Some("not_found"),
            "unique pin must not look like a missing symbol: {payload}"
        );
    }
}

// ─── Name-inferred cross-repo links follow the whole graph ──────────────────

/// Two repositories that call into each other through the other's package:
/// `alpha` imports `betaUtil` from `@org/beta`, `beta` imports `alphaHelper`
/// from `@org/alpha`.
fn write_calling_repos(root: &Path) -> (PathBuf, PathBuf) {
    let alpha = root.join("alpha");
    let beta = root.join("beta");
    write_repo_files(
        &alpha,
        &[
            ("package.json", "{\"name\":\"@org/alpha\"}\n"),
            (
                "src/helper.js",
                "const { betaUtil } = require('@org/beta');\nexport function alphaHelper() { return 1; }\nexport function alphaUses() {\n  return betaUtil();\n}\n",
            ),
        ],
    );
    write_repo_files(
        &beta,
        &[
            ("package.json", "{\"name\":\"@org/beta\"}\n"),
            (
                "src/caller.js",
                "const { alphaHelper } = require('@org/alpha');\nexport function betaCaller() {\n  return alphaHelper();\n}\nexport function betaUtil() { return 2; }\n",
            ),
        ],
    );
    (alpha, beta)
}

fn index_direct(repo: &Path, db: &Path, extra: &[&str]) {
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .args(extra)
        .assert()
        .success();
}

/// Every name-inferred link as (source, target, confidence, link type,
/// evidence), sorted.
fn inferred_links(db: &Path) -> Vec<(String, String, u64, String, String)> {
    let store = nestweaver_store::GraphStore::open_or_create(db).unwrap();
    let mut links: Vec<_> = store
        .list_inferred_cross_repo_links()
        .unwrap()
        .into_iter()
        .map(|(s, t, c, l, e)| (s, t, c.to_bits(), l, e))
        .collect();
    links.sort();
    links
}

fn linked_names(db: &Path) -> Vec<(String, String)> {
    let store = nestweaver_store::GraphStore::open_or_create(db).unwrap();
    let mut names: Vec<_> = store
        .list_all_cross_repo_links(1000)
        .unwrap()
        .into_iter()
        .map(|link| (link.source_name, link.target_name))
        .collect();
    names.sort();
    names
}

fn both_directions() -> Vec<(String, String)> {
    vec![
        ("alphaUses".to_string(), "betaUtil".to_string()),
        ("betaCaller".to_string(), "alphaHelper".to_string()),
    ]
}

fn cross_repo_status(db: &Path) -> serde_json::Value {
    let output = no_daemon_cmd()
        .args([
            "brain",
            "status",
            "--json",
            "--db",
            &db.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    value["cross_repo_links"].clone()
}

/// Indexing alpha then beta, or beta then alpha, stores the same links —
/// both directions, same confidence and type — and leaves nothing owed.
#[test]
fn index_order_does_not_change_inferred_cross_repo_links() {
    let tmp = TempDir::new().unwrap();
    let (alpha, beta) = write_calling_repos(tmp.path());
    let forward = tmp.path().join("forward.lbug");
    let backward = tmp.path().join("backward.lbug");
    index_direct(&alpha, &forward, &[]);
    index_direct(&beta, &forward, &[]);
    index_direct(&beta, &backward, &[]);
    index_direct(&alpha, &backward, &[]);

    assert_eq!(linked_names(&forward), both_directions());
    assert_eq!(inferred_links(&forward), inferred_links(&backward));
    for db in [&forward, &backward] {
        let status = cross_repo_status(db);
        assert_eq!(status["pending"], false, "{status}");
    }
}

/// Re-indexing alpha (forced, or incrementally after an edit) deletes its
/// symbols and, with them, beta's links into it. The run restores them.
#[test]
fn reindexing_a_repository_restores_the_links_into_it() {
    let tmp = TempDir::new().unwrap();
    let (alpha, beta) = write_calling_repos(tmp.path());
    let db = tmp.path().join("graph.lbug");
    index_direct(&alpha, &db, &[]);
    index_direct(&beta, &db, &[]);
    let before = inferred_links(&db);
    assert_eq!(linked_names(&db), both_directions());

    index_direct(&alpha, &db, &["--force"]);
    assert_eq!(inferred_links(&db), before, "a forced re-index");

    // An edit that keeps every symbol where it was (same uids).
    std::fs::write(
        alpha.join("src/helper.js"),
        "const { betaUtil } = require('@org/beta');\nexport function alphaHelper() { return 1; }\nexport function alphaUses() {\n  return betaUtil();\n}\n// edited\n",
    )
    .unwrap();
    index_direct(&alpha, &db, &[]);
    assert_eq!(inferred_links(&db), before, "a re-index after an edit");
}

/// With the parse cache corrupt, the run re-parses the other repository
/// from its working tree; when that content is gone too, the pass refuses,
/// leaves the stored links alone, and `brain status` discloses the debt.
#[test]
fn a_corrupt_parse_cache_reparses_or_refuses_without_losing_links() {
    let tmp = TempDir::new().unwrap();
    let (alpha, beta) = write_calling_repos(tmp.path());
    let db = tmp.path().join("graph.lbug");
    index_direct(&alpha, &db, &[]);
    index_direct(&beta, &db, &[]);
    let before = inferred_links(&db);
    let mut cache = db.as_os_str().to_owned();
    cache.push(".parsed_cache.bin");
    let cache = PathBuf::from(cache);

    std::fs::write(&cache, b"not a parse cache").unwrap();
    index_direct(&beta, &db, &["--force"]);
    assert_eq!(inferred_links(&db), before, "alpha re-parsed from disk");
    assert_eq!(cross_repo_status(&db)["pending"], false);

    std::fs::write(&cache, b"not a parse cache").unwrap();
    // The first run's re-parse of alpha went to the cache's log: lose it too.
    let _ = std::fs::remove_file(cache.with_extension("log"));
    std::fs::write(
        alpha.join("src/helper.js"),
        "export function somethingElse() { return 3; }\n",
    )
    .unwrap();
    // beta is unchanged, so this run writes no symbol; only the pass could
    // touch the links, and it must refuse rather than drop alpha's.
    index_direct(&beta, &db, &[]);
    assert_eq!(inferred_links(&db), before);
    let status = cross_repo_status(&db);
    assert_eq!(status["pending"], true, "{status}");
    assert!(
        status["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("changed since it was indexed")),
        "{status}"
    );
    let text = no_daemon_cmd()
        .args(["brain", "status", "--db", &db.display().to_string()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("Cross-repo links: being re-inferred"),
        "{stdout}"
    );
}

/// Counterweight: repositories that never call each other get no links.
#[test]
fn repositories_without_cross_calls_get_no_inferred_links() {
    let tmp = TempDir::new().unwrap();
    let one = tmp.path().join("one");
    let two = tmp.path().join("two");
    write_repo_files(
        &one,
        &[(
            "src/a.js",
            "export function oneOnly() { return localOne(); }\nexport function localOne() { return 1; }\n",
        )],
    );
    write_repo_files(
        &two,
        &[(
            "src/b.js",
            "export function twoOnly() { return localTwo(); }\nexport function localTwo() { return 2; }\n",
        )],
    );
    let db = tmp.path().join("graph.lbug");
    index_direct(&one, &db, &[]);
    index_direct(&two, &db, &[]);
    assert!(inferred_links(&db).is_empty());
    assert_eq!(cross_repo_status(&db)["pending"], false);
}

/// A direct `nestweaver watch` has no daemon to pay the cross-repo link debt
/// its batches record, so it runs the relinker itself: an edit in alpha
/// drops beta's links into it, and they are back, with the debt cleared,
/// after the quiet period. The watch then exits cleanly on SIGINT.
#[test]
fn a_direct_watch_restores_cross_repo_links_and_clears_the_debt() {
    let tmp = TempDir::new().unwrap();
    let (alpha, beta) = write_calling_repos(tmp.path());
    let db = tmp.path().join("graph.lbug");
    index_direct(&alpha, &db, &[]);
    index_direct(&beta, &db, &[]);
    drop(beta);
    let before = inferred_links(&db);
    assert_eq!(before.len(), 2);

    let mut sidecar = db.as_os_str().to_owned();
    sidecar.push(".cross_repo_links.json");
    let sidecar = PathBuf::from(sidecar);
    let pending = || {
        std::fs::read_to_string(&sidecar)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|state| state.get("pending").is_some_and(|p| !p.is_null()))
    };
    assert!(!pending());

    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("nestweaver"))
        .args([
            "watch",
            &alpha.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    struct Kill(u32);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = StdCommand::new("kill")
                .args(["-9", &self.0.to_string()])
                .status();
        }
    }
    let _guard = Kill(child.id());
    let wait = |done: &dyn Fn() -> bool, secs: u64| {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while !done() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        done()
    };
    // Give the watcher time to subscribe, then edit until a batch records
    // the debt (an edit before the subscription is not seen).
    let helper = alpha.join("src/helper.js");
    let original = std::fs::read_to_string(&helper).unwrap();
    let mut saw_debt = false;
    for attempt in 0..6 {
        std::thread::sleep(Duration::from_secs(2));
        std::fs::write(&helper, format!("{original}// edit {attempt}\n")).unwrap();
        if wait(&pending, 6) {
            saw_debt = true;
            break;
        }
    }
    assert!(saw_debt, "a watch batch records the cross-repo link debt");
    assert!(
        wait(&|| !pending(), 30),
        "the watch's relinker clears the debt"
    );

    StdCommand::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "watch exits cleanly: {status:?}");
    assert_eq!(inferred_links(&db), before, "the links are restored");
}
