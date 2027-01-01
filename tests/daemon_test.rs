//! Integration tests for the NestWeaver daemon lifecycle.
//!
//! These tests exercise the full daemon path: start, stop, auto-start, crash
//! recovery, concurrent MCP queries, and brain_add_source through the daemon.
//!
//! Run with:
//!   cargo test --test daemon_test -- --test-threads=1

#[test]
fn daemon_brain_status_text_with_user_upstream_has_a_live_reactor() {
    let output = std::process::Command::new("python3")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .arg(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/support/release_brain_status_upstream.py"),
        )
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("ordinary text-status fixture must execute");
    assert!(
        output.status.success(),
        "ordinary text status failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn daemon_indexes_registered_git_with_and_without_a_watcher() {
    let output = std::process::Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/support/local_git_catchup.py"),
        )
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("local Git catch-up fixture must execute");
    assert!(
        output.status.success(),
        "local Git catch-up failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn backup_restore_prints_copyable_commands_after_startup_failure() {
    let output = std::process::Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/support/restore_startup_guidance.py"),
        )
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_nestweaver"))
        .output()
        .expect("restore startup guidance fixture must execute");
    assert!(
        output.status.success(),
        "restore startup guidance failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[path = "helpers/catalogue_contract.rs"]
mod catalogue_contract;

#[path = "helpers/status_observation.rs"]
mod status_observation;

use assert_cmd::Command;
use nestweaver_engine::{load_filemeta_sidecar, save_filemeta_sidecar, sidecar_path};
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use std::io::Write;
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;

#[cfg(unix)]
fn closed_pipe_stdout() -> Stdio {
    use std::os::fd::FromRawFd;
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "create pipe");
    assert_eq!(unsafe { libc::close(fds[0]) }, 0, "close pipe reader");
    // SAFETY: pipe returned an owned write descriptor, and Stdio takes sole
    // ownership through File.
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    Stdio::from(writer)
}

/// Helper: build a `Command` for the `nestweaver` binary **without** setting
/// `NESTWEAVER_NO_DAEMON`. This is the key difference from `cli_test.rs`'s
/// `nestweaver_cmd()` — we want the daemon path exercised.
fn daemon_cmd() -> Command {
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    // nw-261: pin miette's render width so a diagnostic phrase cannot be split
    // mid-assertion by the runner's terminal geometry. A test asserting WHAT a
    // message says must not depend on HOW WIDE the terminal was. Tests that
    // exercise wrapping itself override or remove this deliberately.
    cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000");
    cmd.env_remove("NESTWEAVER_NO_DAEMON");
    // Non-macOS retains the daemonized start backend.
    #[cfg(not(target_os = "macos"))]
    cmd.env("NESTWEAVER_DAEMON_FORK", "1");
    cmd
}

/// Build a daemon command with the same environment a user gets from a normal
/// shell.
fn normal_daemon_cmd() -> Command {
    let mut cmd = Command::cargo_bin("nestweaver").unwrap();
    // nw-261: pin miette's render width so a diagnostic phrase cannot be split
    // mid-assertion by the runner's terminal geometry. A test asserting WHAT a
    // message says must not depend on HOW WIDE the terminal was. Tests that
    // exercise wrapping itself override or remove this deliberately.
    cmd.env("NESTWEAVER_DIAGNOSTIC_WIDTH", "1000");
    cmd.env_remove("NESTWEAVER_NO_DAEMON");
    cmd.env_remove("NESTWEAVER_DAEMON_PIDFILE_LOCK_HELD");
    cmd
}

#[cfg(target_os = "macos")]
fn process_command(pid: i32) -> String {
    let output = StdCommand::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .expect("ps must inspect the daemon child");
    assert!(output.status.success(), "ps failed for PID {pid}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Helper: build a `Command` with `NESTWEAVER_NO_DAEMON=1` for initial DB
/// creation (before daemon tests).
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

/// Isolate HOME/XDG so autostart never shares a pidfile or socket with
/// kory-brain / launchd `io.kehl.nestweaver.c37ccf01`.
fn isolate_nestweaver_cmd(cmd: &mut Command, home: &Path) {
    cmd.env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_UPSTREAM")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", home.join("sock"))
        .env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "5");
}

/// Share only the explicitly registered, private Linux CI fixture root.
/// An arbitrary TMPDIR or HOME must never exempt unrelated daemon identities.
#[cfg(unix)]
fn registered_pidfile_reap_root(
    scratch: Option<&std::ffi::OsStr>,
    tmpdir: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let scratch = std::fs::canonicalize(scratch?).ok()?;
    let tmpdir = std::fs::canonicalize(tmpdir?).ok()?;
    let system_tmp = std::fs::canonicalize("/tmp").ok()?;
    if scratch != tmpdir || scratch == system_tmp || !scratch.starts_with(&system_tmp) {
        return None;
    }
    let meta = std::fs::metadata(&scratch).ok()?;
    // SAFETY: getuid reads the real UID and takes no arguments.
    let uid = unsafe { libc::getuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return None;
    }
    Some(scratch)
}

fn pidfile_reap_scratch() -> tempfile::TempDir {
    #[cfg(unix)]
    if let Some(base) = registered_pidfile_reap_root(
        std::env::var_os("NW_FIXTURE_SCRATCH_ROOT").as_deref(),
        std::env::var_os("TMPDIR").as_deref(),
    ) {
        // Keep the socket path below sockaddr_un's limit under the CI root.
        return tempfile::Builder::new()
            .prefix("nw-pr-")
            .tempdir_in(base)
            .expect("create registered pidfile-reap scratch");
    }
    tempfile::Builder::new()
        .prefix("nw-pidfile-reap-")
        .tempdir_in("/tmp")
        .expect("create /tmp/nw-pidfile-reap-* scratch")
}

#[cfg(unix)]
#[test]
fn daemon_pidfile_reap_root_requires_private_matching_registered_tmp() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new()
        .prefix("nwf-test-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = root.path().as_os_str();
    assert_eq!(
        registered_pidfile_reap_root(Some(base), Some(base)),
        Some(root.path().canonicalize().unwrap())
    );
    assert!(registered_pidfile_reap_root(Some(base), None).is_none());
    assert!(registered_pidfile_reap_root(Some(base), Some(std::ffi::OsStr::new("/tmp"))).is_none());
    assert!(
        registered_pidfile_reap_root(
            Some(std::ffi::OsStr::new("/tmp")),
            Some(std::ffi::OsStr::new("/tmp"))
        )
        .is_none()
    );
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(registered_pidfile_reap_root(Some(base), Some(base)).is_none());
}

fn copy_graph_into(src_db: &Path, dest_dir: &Path) -> std::path::PathBuf {
    let name = src_db.file_name().expect("db file name");
    let stem = name.to_string_lossy();
    let parent = src_db.parent().expect("db parent");
    for entry in std::fs::read_dir(parent).unwrap() {
        let entry = entry.unwrap();
        let fname = entry.file_name();
        let s = fname.to_string_lossy();
        if s == stem || s.starts_with(&format!("{stem}.")) {
            std::fs::copy(entry.path(), dest_dir.join(&fname)).unwrap();
        }
    }
    dest_dir.join(name)
}

fn isolated_pidfile(home: &Path, db_path: &Path) -> std::path::PathBuf {
    let instance_id = nestweaver_daemon::instance_id_from_db_path(db_path);
    home.join("runtime")
        .join("nestweaver")
        .join(instance_id)
        .join("daemon.pid")
}

/// Build a daemon subcommand with the correct arg order:
///   `nestweaver daemon --db <path> <action> [extra_args...]`
fn daemon_action_cmd(db_path: &Path, action: &str) -> Command {
    let mut cmd = daemon_cmd();
    cmd.args(["daemon", "--db", &db_path.display().to_string(), action]);
    cmd
}

/// Start a daemon and wait until its Unix socket is accepting connections.
///
/// Tests synchronize on readiness instead of guessing how long startup takes,
/// especially when the workspace suite starts several daemons in parallel.
fn start_daemon(db_path: &Path) {
    daemon_action_cmd(db_path, "start").assert().success();

    let instance_id = nestweaver_daemon::instance_id_from_db_path(db_path);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    let readiness = wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || stop_daemon_noting_failure(db_path),
    );
    let Err(last_error) = readiness else {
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

#[test]
fn daemon_readiness_timeout_runs_cleanup_before_returning_error() {
    let cleaned = std::cell::Cell::new(false);
    let error = wait_for_daemon_readiness(
        Duration::ZERO,
        Duration::ZERO,
        || {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not ready",
            ))
        },
        || cleaned.set(true),
    )
    .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(cleaned.get());
}

/// Create a minimal git repo with a JS file for indexing.
fn write_test_repo(dir: &Path) {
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

/// Create a minimal vault (directory with `.md` files, no `.obsidian/`).
fn write_test_vault(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("note1.md"),
        "# Hello\nThis is a test note.\n## Section\nSome content.",
    )
    .unwrap();
    std::fs::write(
        dir.join("note2.md"),
        "# World\nAnother note with [[Hello]] link.",
    )
    .unwrap();
}

/// Resolve the path to the built `nestweaver` binary (same as what
/// `Command::cargo_bin` uses).
fn bin_path() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin("nestweaver")
}

/// Run a prepared `daemon stop` command and report a failure instead of
/// discarding it. Exit 0 is success, including for a daemon that is not
/// running; a non-zero exit, a signal (a panic exits 101) or a command that
/// cannot be spawned is an `Err` carrying the captured stderr (nw-1043).
fn stop_daemon_checked_with(mut stop: Command) -> Result<(), String> {
    let output = stop
        .output()
        .map_err(|error| format!("`daemon stop` could not run: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "`daemon stop` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    ))
}

/// Stop the daemon for a given DB path and surface any failure.
fn stop_daemon_checked(db_path: &Path) -> Result<(), String> {
    stop_daemon_checked_with(daemon_action_cmd(db_path, "stop"))
}

/// Fail the test for a stop failure, unless the test is already failing: a
/// panic inside `drop` during unwinding aborts the process and hides the
/// original failure, so then the stop failure is only printed.
fn report_stop_failure(result: Result<(), String>) {
    if let Err(message) = stop_failure_verdict(
        result,
        std::thread::panicking(),
        &mut std::io::stderr().lock(),
    ) {
        panic!("{message}");
    }
}

/// The decision behind [`report_stop_failure`]: a stop failure is written to
/// `notice`; it also becomes an `Err` (the panic message) unless the thread is
/// already panicking.
fn stop_failure_verdict(
    result: Result<(), String>,
    already_panicking: bool,
    notice: &mut dyn Write,
) -> Result<(), String> {
    let Err(failure) = result else {
        return Ok(());
    };
    if already_panicking {
        let _ = writeln!(
            notice,
            "cleanup could not stop the daemon (test already failing): {failure}"
        );
        Ok(())
    } else {
        Err(format!("cleanup could not stop the daemon: {failure}"))
    }
}

/// Stop the daemon for a given DB path; a failed stop fails the test.
fn stop_daemon(db_path: &Path) {
    report_stop_failure(stop_daemon_checked(db_path));
}

/// Stop for a path that is already reporting its own failure (a readiness
/// timeout): print a stop failure rather than replace that message.
fn stop_daemon_noting_failure(db_path: &Path) {
    note_stop_failure(stop_daemon_checked(db_path));
}

/// Print (never panic on) a stop failure; see [`stop_daemon_noting_failure`].
fn note_stop_failure(result: Result<(), String>) {
    if let Err(failure) = result {
        eprintln!("cleanup could not stop the daemon: {failure}");
    }
}

/// A stand-in `nestweaver` for the stop helper: `sh <script>` so no freshly
/// written file is exec'd (avoids a text-file-busy race between test threads).
fn fake_stop_command(dir: &Path, script: &str) -> Command {
    let path = dir.join("fake-nestweaver.sh");
    std::fs::write(&path, script).unwrap();
    let mut cmd = Command::new("sh");
    cmd.arg(&path);
    cmd
}

#[test]
fn a_failing_daemon_stop_fails_the_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let crashing = fake_stop_command(
        dir.path(),
        "echo 'there is no reactor running' >&2\nexit 101\n",
    );
    let error = stop_daemon_checked_with(crashing).expect_err("exit 101 must be an error");
    assert!(error.contains("there is no reactor running"), "{error}");
    assert!(error.contains("101"), "{error}");

    let unrunnable = Command::new("/nonexistent/nestweaver-fake");
    let error = stop_daemon_checked_with(unrunnable).expect_err("a spawn failure must be an error");
    assert!(error.contains("could not run"), "{error}");
}

#[test]
fn a_stop_of_a_stopped_daemon_is_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let stopped = fake_stop_command(dir.path(), "echo 'daemon is not running'\nexit 0\n");
    stop_daemon_checked_with(stopped).expect("exit 0 with `not running` must stay Ok");

    // The real binary against a database that never had a daemon.
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = scratch.path().join("never-started.lbug");
    let mut stop = daemon_action_cmd(&db_path, "stop");
    isolate_nestweaver_cmd(&mut stop, &home);
    stop_daemon_checked_with(stop).expect("stopping a daemon that never ran must stay Ok");
}

#[test]
fn a_panicking_test_with_a_failing_guard_stop_keeps_the_body_panic() {
    // The verdict: not panicking -> the stop failure fails the test.
    let mut notice = Vec::new();
    let verdict = stop_failure_verdict(Err("stop crashed".into()), false, &mut notice);
    assert_eq!(
        verdict,
        Err("cleanup could not stop the daemon: stop crashed".to_string())
    );
    // Already panicking -> print to the notice sink and do not panic again.
    let mut notice = Vec::new();
    assert_eq!(
        stop_failure_verdict(Err("stop crashed".into()), true, &mut notice),
        Ok(())
    );
    let notice = String::from_utf8(notice).unwrap();
    assert!(notice.contains("stop crashed"), "{notice}");
    assert!(notice.contains("already failing"), "{notice}");
    assert_eq!(stop_failure_verdict(Ok(()), true, &mut Vec::new()), Ok(()));

    // A real guard whose stop fails, dropped while the body panics: the
    // original panic message survives and the process does not abort.
    struct FailingStopGuard(std::path::PathBuf);
    impl Drop for FailingStopGuard {
        fn drop(&mut self) {
            report_stop_failure(stop_daemon_checked_with(fake_stop_command(
                &self.0,
                "echo 'stop crashed' >&2\nexit 101\n",
            )));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let caught = std::panic::catch_unwind(move || {
        let _guard = FailingStopGuard(path);
        panic!("the test body failed first");
    })
    .expect_err("the body panics");
    let message = caught
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| caught.downcast_ref::<String>().cloned())
        .unwrap();
    assert_eq!(message, "the test body failed first");

    // Not panicking: the same guard fails the test with the stop failure.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let caught = std::panic::catch_unwind(move || {
        let _guard = FailingStopGuard(path);
    })
    .expect_err("a clean body with a failing stop must fail");
    let message = caught
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| caught.downcast_ref::<&str>().map(|m| m.to_string()))
        .unwrap();
    assert!(message.contains("stop crashed"), "{message}");
}

/// RAII guard that stops the daemon on drop — ensures cleanup even on panic.
struct DaemonGuard {
    db_path: std::path::PathBuf,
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

/// Like [`DaemonGuard`], but stops through the same isolated HOME/XDG the
/// test used to start — otherwise `daemon stop` looks at the process-default
/// runtime dir and leaves the scratch daemon running.
struct IsolatedDaemonGuard {
    db_path: std::path::PathBuf,
    home: std::path::PathBuf,
}

impl IsolatedDaemonGuard {
    fn new(db_path: &Path, home: &Path) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            home: home.to_path_buf(),
        }
    }
}

impl Drop for IsolatedDaemonGuard {
    fn drop(&mut self) {
        let mut stop = daemon_action_cmd(&self.db_path, "stop");
        isolate_nestweaver_cmd(&mut stop, &self.home);
        report_stop_failure(stop_daemon_checked_with(stop));
    }
}

#[cfg(target_os = "macos")]
struct LaunchdTestGuard {
    db_path: std::path::PathBuf,
    root: std::path::PathBuf,
    instance_id: String,
    cleaned: std::cell::Cell<bool>,
}

#[cfg(target_os = "macos")]
impl LaunchdTestGuard {
    fn new(db_path: &Path, root: &Path) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            root: root.to_path_buf(),
            instance_id: nestweaver_daemon::instance_id_from_db_path(db_path),
            cleaned: std::cell::Cell::new(false),
        }
    }

    fn cleanup(&self) {
        // Idempotent: an explicit call followed by Drop must not stop twice.
        if self.cleaned.replace(true) {
            return;
        }
        // Finish every cleanup step first so a failed stop leaves no files
        // behind, then fail the test (or only print when already failing).
        let stopped = stop_daemon_checked(&self.db_path);
        let _ = nestweaver_daemon::launchd::stop_and_uninstall(&self.instance_id);
        let _ = std::fs::remove_dir_all(nestweaver_daemon::runtime_dir(&self.instance_id));
        let _ = std::fs::remove_dir_all(nestweaver_daemon::log_dir(&self.instance_id));
        let _ = std::fs::remove_dir_all(&self.root);
        report_stop_failure(stopped);
    }
}

#[cfg(target_os = "macos")]
impl Drop for LaunchdTestGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Send an MCP JSON-RPC request sequence (initialize + notification + tool call)
/// to `nestweaver mcp` and return the stdout.
fn mcp_tool_call(db_path: &Path, tool_name: &str, arguments: serde_json::Value) -> String {
    mcp_tool_call_in_mode(db_path, tool_name, arguments, McpMode::Direct)
}

#[derive(Clone, Copy)]
enum McpMode {
    Direct,
    Daemon,
}

fn mcp_tool_call_in_mode(
    db_path: &Path,
    tool_name: &str,
    arguments: serde_json::Value,
    mode: McpMode,
) -> String {
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } }
    });
    let init_notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let tool_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": tool_name, "arguments": arguments }
    });

    let input = format!(
        "{}\n{}\n{}\n",
        serde_json::to_string(&init_req).unwrap(),
        serde_json::to_string(&init_notif).unwrap(),
        serde_json::to_string(&tool_req).unwrap(),
    );

    let mut command = StdCommand::new(bin_path());
    command.args(["mcp", "--db", &db_path.display().to_string()]);
    match mode {
        McpMode::Direct => {
            command
                .env("NESTWEAVER_NO_DAEMON", "1")
                .env("NESTWEAVER_ALLOW_NO_DAEMON", "1");
        }
        McpMode::Daemon => {
            command
                .env_remove("NESTWEAVER_NO_DAEMON")
                .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
                .env_remove("NESTWEAVER_UPSTREAM");
            #[cfg(not(target_os = "macos"))]
            command.env("NESTWEAVER_DAEMON_FORK", "1");
        }
    }
    let mut child = command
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
    // Close stdin so MCP server exits after processing.
    drop(child.stdin.take());

    let output = child.wait_with_output().expect("failed to read mcp output");
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn mcp_raw_in_mode(db_path: &Path, input: &str, mode: McpMode) -> std::process::Output {
    let mut command = StdCommand::new(bin_path());
    command.args(["mcp", "--db", &db_path.display().to_string()]);
    match mode {
        McpMode::Direct => {
            command
                .env("NESTWEAVER_NO_DAEMON", "1")
                .env("NESTWEAVER_ALLOW_NO_DAEMON", "1");
        }
        McpMode::Daemon => {
            command
                .env_remove("NESTWEAVER_NO_DAEMON")
                .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
                .env_remove("NESTWEAVER_UPSTREAM");
            #[cfg(not(target_os = "macos"))]
            command.env("NESTWEAVER_DAEMON_FORK", "1");
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn nestweaver mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    child.wait_with_output().expect("failed to read mcp output")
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

/// Create a DB whose indexed repo belongs to a specific instance.
fn create_db_for_instance(repo_dir: &Path, db_path: &Path, instance: &str) {
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            instance,
        ])
        .assert()
        .success();
}

/// Ensure the source repo has a filemeta slice and a persisted PageRank sentinel.
fn seed_deletion_sidecars(db_path: &Path, repo_uid: &str) {
    let filemeta_path = sidecar_path(db_path, ".filemeta.json");
    let mut filemeta = load_filemeta_sidecar(&filemeta_path);
    filemeta.repos.entry(repo_uid.to_string()).or_default();
    save_filemeta_sidecar(&filemeta, &filemeta_path).unwrap();
    std::fs::write(
        sidecar_path(db_path, ".pagerank.json"),
        r#"{"rank-sentinel":0.75}"#,
    )
    .unwrap();
}

/// Index a repo through the daemon (no NESTWEAVER_NO_DAEMON).
fn index_via_daemon(repo_dir: &Path, db_path: &Path) {
    daemon_cmd()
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

// ─── Tests ──────────────────────────────────────────────────────────────────

#[test]
fn mcp_jsonrpc_envelope_validation_matches_direct_and_daemon_modes() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("db").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let input = concat!(
        "{\"jsonrpc\":\"1.0\",\"id\":\"bad-version\",\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":[],\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":\"string-id\",\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n",
        "[{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"},",
        "{\"jsonrpc\":\"2.0\",\"id\":false,\"method\":\"ping\"},",
        "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"},",
        "{\"jsonrpc\":\"2.0\",\"method\":\"ping\"},",
        "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}]\n",
    );

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    let mut baseline: Option<Vec<serde_json::Value>> = None;
    for (label, mode) in [("direct", McpMode::Direct), ("daemon", McpMode::Daemon)] {
        let output = mcp_raw_in_mode(&db_path, input, mode);
        assert!(
            output.status.success(),
            "{label} MCP exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let frames: Vec<serde_json::Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).expect("stdout line must be one JSON frame"))
            .collect();
        assert_eq!(frames.len(), 8, "{label}: notification emitted a frame");

        for frame in &frames[..4] {
            assert_eq!(frame["jsonrpc"], "2.0");
            assert_eq!(frame["error"]["code"], -32600);
        }
        assert_eq!(frames[0]["id"], "bad-version");
        for frame in &frames[1..4] {
            assert_eq!(frame["id"], serde_json::Value::Null);
        }
        assert_eq!(frames[4]["id"], serde_json::Value::Null);
        assert_eq!(frames[4]["result"], serde_json::json!({}));
        assert_eq!(frames[5]["id"], "string-id");
        assert_eq!(frames[6]["id"], 42);

        let batch = frames[7]
            .as_array()
            .expect("batch response must be an array");
        assert_eq!(batch.len(), 4, "batch notification must be omitted");
        assert_eq!(batch[0]["error"]["code"], -32600);
        assert_eq!(batch[0]["id"], 1);
        assert_eq!(batch[1]["error"]["code"], -32600);
        assert_eq!(batch[1]["id"], serde_json::Value::Null);
        assert_eq!(batch[2]["id"], serde_json::Value::Null);
        assert_eq!(batch[2]["result"], serde_json::json!({}));
        assert_eq!(batch[3]["id"], 8);

        if let Some(expected) = &baseline {
            assert_eq!(&frames, expected, "direct/daemon wire behavior diverged");
        } else {
            baseline = Some(frames);
        }
    }

    // A ping-only daemon-mode run could false-green through a local fallback.
    // These fields are injected by the daemon's `brain_status_json` wrapper
    // and are absent from direct MCP dispatch, so they pin that the proxy half
    // reached the daemon even for a local UDS daemon (`server_mode == false`).
    let sentinel = mcp_raw_in_mode(
        &db_path,
        concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":\"daemon-sentinel\",\"method\":\"tools/call\",\"params\":{\"name\":\"brain_status\",\"arguments\":{}}}\n"
        ),
        McpMode::Daemon,
    );
    assert!(
        sentinel.status.success(),
        "daemon MCP sentinel failed: {}",
        String::from_utf8_lossy(&sentinel.stderr)
    );
    let sentinel: serde_json::Value = String::from_utf8(sentinel.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|frame| frame["id"] == "daemon-sentinel")
        .expect("a daemon sentinel response");
    assert_eq!(sentinel["id"], "daemon-sentinel");
    let structured = &sentinel["result"]["structuredContent"];
    assert!(
        structured.get("embedding_status").is_some(),
        "daemon brain_status must inject embedding_status: {sentinel}"
    );
    assert!(
        structured.get("queue_depth").is_some(),
        "daemon brain_status must inject queue_depth: {sentinel}"
    );
}

fn write_ui_authorization_config(dir: &Path, config: &Path, table: &str) {
    std::fs::write(
        config,
        format!(
            r#"
instance_id = "ui-authorization-fixture"
repos = []

[snapshot_storage]
backend = "local"
path = "{}"

[workspace]
backend = "local"
path = "{}"

[inference]
endpoint = "http://127.0.0.1:11434"
embedding_model = "unused"
summary_model = "unused"

[git]
credential_method = "gh"

[authz.{table}]
fixture = []
"#,
            dir.join("snapshots").display(),
            dir.join("workspace").display(),
        ),
    )
    .unwrap();
}

#[test]
fn direct_ui_refuses_repository_or_project_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("instance.toml");
    let db = dir.path().join("brain.lbug");
    for table in ["rules", "project_rules"] {
        write_ui_authorization_config(dir.path(), &config, table);
        no_daemon_cmd()
            .args(["ui", "--no-open", "--db"])
            .arg(&db)
            .arg("--config")
            .arg(&config)
            .timeout(Duration::from_secs(10))
            .assert()
            .failure()
            .stderr(contains("The loopback web UI cannot start"))
            .stderr(contains("allow_unrestricted_loopback_ui"));
        assert!(!db.exists(), "the UI must refuse before opening the store");
    }
}

#[test]
fn direct_mcp_fails_closed_on_config_and_exposes_only_read_tools() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    write_test_repo(&repo_dir);

    let missing_config = dir.path().join("missing.toml");
    let output = StdCommand::new(bin_path())
        .args(["mcp", "--no-daemon", "--db"])
        .arg(&db_path)
        .arg("--config")
        .arg(&missing_config)
        .env("NESTWEAVER_NO_DAEMON", "1")
        .env("NESTWEAVER_ALLOW_NO_DAEMON", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "config error polluted MCP stdout");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("loading --config"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !db_path.exists(),
        "explicit config must fail before graph open"
    );

    create_db(&repo_dir, &db_path);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"brain_add_source\",\"arguments\":{\"path\":\"/tmp/never\"}}}\n"
    );
    let output = mcp_raw_in_mode(&db_path, input, McpMode::Direct);
    assert!(output.status.success());
    let frames = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["id"], 0);
    let page = &frames[1];
    assert_eq!(page["id"], 1);
    assert_eq!(page["jsonrpc"], "2.0");
    assert!(page.get("error").is_none(), "{page}");
    let full = nestweaver_mcp::tools::tool_list(false, false);
    assert_eq!(
        full["tools"].as_array().unwrap().len(),
        43,
        "complete default profile"
    );
    let expected: Vec<_> = full["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| {
            !nestweaver_mcp::http::MUTATING_TOOLS.contains(&tool["name"].as_str().unwrap())
        })
        .cloned()
        .collect();
    catalogue_contract::assert_complete_catalogue_page(&page["result"], &expected);
    let tools = page["result"]["tools"].as_array().unwrap();
    for mutator in nestweaver_mcp::http::MUTATING_TOOLS {
        assert!(
            tools.iter().all(|tool| tool["name"] != *mutator),
            "direct tools/list exposed {mutator}"
        );
    }
    assert_eq!(frames[2]["id"], 2);
    assert_eq!(frames[2]["jsonrpc"], "2.0");
    assert_eq!(frames[2]["result"]["isError"], true);
    assert!(
        frames[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("direct read-only mode")
    );

    let instance = nestweaver_daemon::instance_id_from_db_path(&db_path);
    assert!(
        !nestweaver_daemon::pidfile_path(&instance).exists(),
        "direct mutator rejection must not autostart a daemon"
    );
}

#[test]
fn daemon_start_stop() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("testdb").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start daemon.
    start_daemon(&db_path);

    // Status: should report running.
    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("running"));

    // Stop daemon.
    daemon_action_cmd(&db_path, "stop").assert().success();
    std::thread::sleep(Duration::from_secs(1));

    // Status: should report not running.
    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("not running"));
}

/// A duplicate repository name reaches the terminal of whoever runs
/// `daemon start` or `daemon restart --config`, not only the daemon log.
#[test]
fn daemon_start_and_restart_show_soft_config_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("warn").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    // No pre-built database: `daemon start` creates it, and no earlier command
    // may autostart a daemon bound to compiled defaults.
    let _guard = DaemonGuard::new(&db_path);

    let write_config = |name: &str, repos: &str, extra: &str| {
        let path = dir.path().join(name);
        std::fs::write(
            &path,
            format!(
                r#"
instance_id = "warn-{id}"
{repos}
[snapshot_storage]
backend = "local"
path = "{snap}"

[workspace]
backend = "local"
path = "{work}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
{extra}"#,
                id = name.trim_end_matches(".toml"),
                snap = dir.path().join("snapshots").display(),
                work = dir.path().join("workspace").display(),
            ),
        )
        .unwrap();
        path
    };
    let weights = write_config(
        "weights.toml",
        "repos = []\n",
        "\n[embedding]\nweight_ppr = 0.5\nweight_bm25 = 0.5\nweight_semantic = 0.5\n",
    );
    let duplicate = write_config(
        "duplicate.toml",
        "",
        &format!(
            "\n[[repos]]\nurl = \"{a}\"\nname = \"same\"\n\n[[repos]]\nurl = \"{b}\"\nname = \"same\"\n",
            a = dir.path().join("repo-a").display(),
            b = dir.path().join("repo-b").display(),
        ),
    );

    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&weights)
        .assert()
        .success()
        .stderr(predicates::str::contains("must sum to 1.0").not());
    daemon_action_cmd(&db_path, "stop").assert().success();

    let start = daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&duplicate)
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&start.get_output().stderr).into_owned();
    assert_eq!(
        stderr.matches("duplicate [[repos]] name").count(),
        1,
        "start prints the warning once: {stderr}"
    );
    assert!(
        stderr.contains("warning: config "),
        "the prefix names a config, not a --config flag: {stderr}"
    );
    daemon_action_cmd(&db_path, "stop").assert().success();

    // A client autostart has no terminal to show warnings on, so it prints none.
    let autostart = daemon_action_cmd(&db_path, "start")
        .arg("--client-autostart")
        .arg("--config")
        .arg(&weights)
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&autostart.get_output().stderr).into_owned();
    assert!(
        !stderr.contains("must sum to 1.0"),
        "client autostart stays silent: {stderr}"
    );
    daemon_action_cmd(&db_path, "stop").assert().success();

    // A bare start reuses the persisted proportional-weight config without a warning.
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&weights)
        .assert()
        .success();
    daemon_action_cmd(&db_path, "stop").assert().success();
    let persisted = daemon_action_cmd(&db_path, "start").assert().success();
    let stderr = String::from_utf8_lossy(&persisted.get_output().stderr).into_owned();
    assert!(
        !stderr.contains("must sum to 1.0"),
        "a persisted-config start accepts proportional weights: {stderr}"
    );

    let restart = daemon_action_cmd(&db_path, "restart")
        .arg("--config")
        .arg(&weights)
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&restart.get_output().stderr).into_owned();
    assert_eq!(
        stderr.matches("must sum to 1.0").count(),
        0,
        "restart accepts proportional weights: {stderr}"
    );
}

/// nw-1076: a database path that starts with a dash survives autostart. The
/// spawned `daemon start` receives it as `--db=<path>`; as a separate word the
/// child parsed it as a flag cluster and exited 64.
#[cfg(unix)]
#[test]
fn autostart_accepts_a_database_name_that_starts_with_a_dash() {
    struct Stop {
        cwd: std::path::PathBuf,
        home: std::path::PathBuf,
    }
    impl Drop for Stop {
        fn drop(&mut self) {
            let mut stop = daemon_cmd();
            stop.current_dir(&self.cwd)
                .args(["daemon", "--db=-dash.lbug", "stop"]);
            isolate_nestweaver_cmd(&mut stop, &self.home);
            report_stop_failure(stop_daemon_checked_with(stop));
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let work = dir.path().join("work");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    write_test_repo(&repo_dir);
    let _stop = Stop {
        cwd: work.clone(),
        home: home.clone(),
    };

    let mut index = daemon_cmd();
    isolate_nestweaver_cmd(&mut index, &home);
    index
        .current_dir(&work)
        .args(["index", "--repo"])
        .arg(&repo_dir)
        .arg("--db=-dash.lbug")
        .assert()
        .success();
    assert!(
        work.join("-dash.lbug").exists(),
        "the database must be created in the working directory"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn daemon_autostart_does_not_keep_the_callers_writer_open() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = IsolatedDaemonGuard::new(&db_path, &home);

    let (mut reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    let mut autostart = StdCommand::new(bin_path());
    autostart
        .args(["stale-check", "--db"])
        .arg(&db_path)
        .env_remove("NESTWEAVER_NO_DAEMON");
    // SAFETY: fcntl is async-signal-safe. Set inheritance in the child only
    // so the test runner's parallel commands never acquire the writer.
    unsafe {
        autostart.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 || libc::fcntl(fd, libc::F_DUPFD, 64) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut autostart = Command::from_std(autostart);
    isolate_nestweaver_cmd(&mut autostart, &home);
    autostart
        .env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "60")
        .assert()
        .success();
    drop(writer);

    let mut readiness = libc::pollfd {
        fd: reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll receives one initialized entry and a bounded timeout.
    assert_eq!(
        unsafe { libc::poll(&mut readiness, 1, 5_000) },
        1,
        "the caller must see EOF before daemon stop"
    );
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);

    let mut status = daemon_action_cmd(&db_path, "status");
    isolate_nestweaver_cmd(&mut status, &home);
    let status = status.arg("--json").assert().success();
    let status: serde_json::Value = serde_json::from_slice(&status.get_output().stdout).unwrap();
    assert_eq!(
        status["state"], "running",
        "daemon must still serve: {status}"
    );
}

#[cfg(unix)]
#[test]
fn live_daemon_status_pipe_to_head_exits_quietly() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("broken-pipe").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    for args in [
        vec!["daemon", "--db", db_path.to_str().unwrap(), "status"],
        vec!["list-repos", "--db", db_path.to_str().unwrap(), "--json"],
    ] {
        let output = StdCommand::new(bin_path())
            .args(&args)
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .stdout(closed_pipe_stdout())
            .stderr(Stdio::piped())
            .output()
            .expect("run command with a deterministically closed stdout");
        assert!(
            output.status.success(),
            "closed-stdout command {args:?} exited {:?}; stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("panicked"), "unexpected panic: {stderr}");
        assert!(
            !stderr.contains("failed writing to stdout"),
            "broken pipe must be quiet: {stderr}"
        );
    }

    let mut mcp = StdCommand::new(bin_path())
        .args(["mcp", "--db", db_path.to_str().unwrap()])
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .stdin(Stdio::piped())
        .stdout(closed_pipe_stdout())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon-proxy MCP with closed stdout");
    mcp.stdin
        .take()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .unwrap();
    let output = mcp.wait_with_output().expect("wait for MCP closed stdout");
    assert!(
        output.status.success(),
        "MCP closed stdout exited {:?}; stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));

    let output = StdCommand::new("bash")
        .args([
            "-c",
            "set -o pipefail; \"$1\" daemon --db \"$2\" status | head -n 4",
            "nestweaver-broken-pipe-test",
            bin_path().to_str().unwrap(),
            db_path.to_str().unwrap(),
        ])
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .output()
        .expect("run daemon status pipeline");

    assert!(
        output.status.success(),
        "pipeline exited {:?}; stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "unexpected panic: {stderr}");
    assert!(
        !stderr.contains("failed printing to stdout"),
        "unexpected stdout diagnostic: {stderr}"
    );

    for command in [
        "set -o pipefail; \"$1\" list-repos --db \"$2\" --json | head -n 1",
        "set -o pipefail; \"$1\" completions bash | head -n 1",
    ] {
        let output = StdCommand::new("bash")
            .args([
                "-c",
                command,
                "nestweaver-broken-pipe-test",
                bin_path().to_str().unwrap(),
                db_path.to_str().unwrap(),
            ])
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .output()
            .expect("run stdout pipeline");
        assert!(
            output.status.success(),
            "pipeline `{command}` exited {:?}; stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("panicked"),
            "pipeline `{command}` panicked"
        );
    }

    #[cfg(target_os = "linux")]
    {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full is available on Linux");
        let output = StdCommand::new(bin_path())
            .args(["daemon", "--db", db_path.to_str().unwrap(), "status"])
            .env_remove("NESTWEAVER_NO_DAEMON")
            .stdout(Stdio::from(full))
            .stderr(Stdio::piped())
            .output()
            .expect("run status with a failing stdout device");
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("failed writing to stdout"),
            "genuine stdout failure must be diagnostic: {stderr}"
        );
        assert!(!stderr.contains("panicked"), "typed failure leaked a panic");
    }
}

// daemon stop observes process existence through kill(pid, 0). A
// foreground daemon remains a zombie until this test, its parent, reaps
// it. The owned guard also reaps on assertion failure before DaemonGuard
// checks the private instance.
#[cfg(target_os = "linux")]
#[cfg(any(debug_assertions, feature = "ci-direct-tests"))]
struct ForegroundChild(std::process::Child);

#[cfg(target_os = "linux")]
#[cfg(any(debug_assertions, feature = "ci-direct-tests"))]
impl Drop for ForegroundChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            if !wait_until(Duration::from_secs(30), || {
                self.0.try_wait().ok().flatten().is_some()
            }) {
                // Exclusively-owned disposable test process, after a
                // failed graceful cleanup. Never used by production.
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[cfg(debug_assertions)]
#[test]
fn daemon_pidfile_stays_owned_across_blocking_read_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shutdown-blocked.lbug");
    let marker = dir.path().join("read-entered");
    let _guard = DaemonGuard::new(&db);
    let child = StdCommand::new(bin_path())
        .args(["daemon", "--db"])
        .arg(&db)
        .arg("run")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env("NESTWEAVER_TEST_CONNECTION_GRACE_MS", "100")
        .env("NESTWEAVER_TEST_HOLD_BLOCKING_READ", &marker)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ForegroundChild(child);
    let id = nestweaver_daemon::instance_id_from_db_path(&db);
    let pidfile = nestweaver_daemon::pidfile_path(&id);
    let socket = nestweaver_daemon::socket_path(&id);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(nestweaver_client::DaemonClient::wait_healthy(
        &db,
        Duration::from_secs(15),
    ))
    .unwrap();
    let alias = dir.path().join("shutdown-alias.lbug");
    std::fs::hard_link(&db, &alias).unwrap();
    // The daemon-owned backup opens and closes another graph descriptor,
    // which releases its legacy POSIX writer lock. The inode authority must
    // remain held even after the server future returns.
    daemon_cmd()
        .args(["backup", "save"])
        .arg(dir.path().join("baseline.nwsnap.zst"))
        .arg("--db")
        .arg(&db)
        .timeout(Duration::from_secs(15))
        .assert()
        .success()
        .stderr(contains("Backing up via the running daemon"));
    let mut client = rt
        .block_on(nestweaver_client::DaemonClient::connect_existing(&db))
        .unwrap();
    let read = rt.spawn(async move {
        client
            .inner_mut()
            .search(nestweaver_proto::BrainSearchRequest {
                query: "fixture".into(),
                ..Default::default()
            })
            .await
    });
    assert!(wait_until(Duration::from_secs(10), || marker.exists()));
    assert_eq!(unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM) }, 0);
    assert!(wait_until(Duration::from_secs(10), || !socket.exists()));
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "native read still retains runtime"
    );
    assert_eq!(
        std::fs::read_to_string(&pidfile).unwrap().trim(),
        child.0.id().to_string()
    );
    daemon_action_cmd(&db, "run")
        .timeout(Duration::from_secs(5))
        .assert()
        .failure()
        .stderr(contains("already running"));
    let alias_refused = matches!(
        nestweaver_store::acquire_existing_db_write_lease(&alias),
        Err(nestweaver_store::WriteLeaseError::Held)
    );
    std::fs::remove_file(&marker).unwrap();
    assert!(child.0.wait().unwrap().success());
    assert!(
        alias_refused,
        "an alias writer must be refused while the native read drains"
    );
    assert!(nestweaver_store::acquire_existing_db_write_lease(&alias).is_ok());
    read.abort();
    assert!(!pidfile.exists());
    daemon_action_cmd(&db, "start").assert().success();
    daemon_action_cmd(&db, "stop").assert().success();
}

#[cfg(target_os = "linux")]
#[cfg(any(debug_assertions, feature = "ci-direct-tests"))]
#[test]
fn explicit_start_waits_for_matching_booting_incumbent() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("paired-start.lbug");
    let config = dir.path().join("matching.toml");
    let other_config = dir.path().join("different.toml");
    let contents = format!(
        r#"instance_id = "paired-start"
[snapshot_storage]
backend = "local"
path = "{}"
[workspace]
backend = "local"
path = "{}"
[inference]
endpoint = "http://127.0.0.1:9"
embedding_model = "offline"
summary_model = "offline"
[git]
credential_method = "ssh"
"#,
        dir.path().join("snapshots").display(),
        dir.path().join("workspace").display()
    );
    std::fs::write(&config, &contents).unwrap();
    std::fs::write(&other_config, &contents).unwrap();
    let _guard = DaemonGuard::new(&db);
    let child = StdCommand::new(bin_path())
        .args(["daemon", "--db"])
        .arg(&db)
        .args(["run", "--config"])
        .arg(&config)
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env("NESTWEAVER_TEST_BOOT_DELAY_MS", "2500")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ForegroundChild(child);
    let id = nestweaver_daemon::instance_id_from_db_path(&db);
    let pidfile = nestweaver_daemon::pidfile_path(&id);
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&pidfile).is_ok_and(|pid| pid.trim() == child.0.id().to_string())
    }));
    assert!(std::os::unix::net::UnixStream::connect(nestweaver_daemon::socket_path(&id)).is_err());
    daemon_action_cmd(&db, "start")
        .arg("--config")
        .arg(&config)
        .timeout(Duration::from_secs(20))
        .assert()
        .success();
    daemon_action_cmd(&db, "start")
        .arg("--config")
        .arg(&other_config)
        .timeout(Duration::from_secs(5))
        .assert()
        .failure()
        .stderr(contains("does not match"));
    // Reap concurrently with the CLI stop. Waiting for stop before wait()
    // is a deadlock: the CLI cannot distinguish a zombie from a live PID.
    std::thread::scope(|scope| {
        let reaper = scope.spawn(|| {
            let mut exit = None;
            assert!(
                wait_until(Duration::from_secs(30), || {
                    exit = child.0.try_wait().unwrap();
                    exit.is_some()
                }),
                "foreground daemon did not exit"
            );
            exit.unwrap()
        });
        daemon_action_cmd(&db, "stop")
            .env("NESTWEAVER_STOP_GRACE_SECS", "30")
            .timeout(Duration::from_secs(35))
            .assert()
            .success();
        assert!(reaper.join().unwrap().success());
    });
}

#[cfg(not(target_os = "macos"))]
#[test]
fn daemon_normal_fork_start_hands_off_pidfile_lock_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("normal-start").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let _guard = DaemonGuard::new(&db_path);

    let mut start = normal_daemon_cmd();
    start
        .args(["daemon", "--db", &db_path.display().to_string(), "start"])
        .assert()
        .success();

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || {
            let mut stop = normal_daemon_cmd();
            stop.args(["daemon", "--db", &db_path.display().to_string(), "stop"]);
            note_stop_failure(stop_daemon_checked_with(stop));
        },
    )
    .expect("normal daemon start must leave a live child accepting connections");

    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let first_pid = std::fs::read_to_string(&pidfile).expect("live daemon must own a pidfile");

    let mut second = normal_daemon_cmd();
    second
        .args(["daemon", "--db", &db_path.display().to_string(), "start"])
        .assert()
        .success()
        .stderr(contains("already running"));
    assert_eq!(
        std::fs::read_to_string(&pidfile).unwrap(),
        first_pid,
        "a rejected second start must not replace the live daemon owner"
    );

    let mut status = normal_daemon_cmd();
    status
        .args(["daemon", "--db", &db_path.display().to_string(), "status"])
        .assert()
        .success()
        .stdout(contains("running"));

    let mut stop = normal_daemon_cmd();
    stop.args(["daemon", "--db", &db_path.display().to_string(), "stop"])
        .assert()
        .success();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while (pidfile.exists() || socket.exists()) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!pidfile.exists(), "clean stop must retire the pidfile");
    assert!(!socket.exists(), "clean stop must retire the socket");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_autostart_temp_db_spawns_daemon_run_without_plist() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("normal-start").join("test.lbug");
    let config_path = dir.path().join("nestweaver-instance.toml");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    // A VALID minimal config. This test is about plist behaviour, not config
    // validation, and it previously wrote an EMPTY file — which
    // `InstanceConfig` rightly rejects, since `instance_id` is deliberately
    // required (an instance that defaults silently is what splits a graph
    // across two instances). The test therefore failed on macOS for a reason
    // unrelated to what it asserts, and Linux CI never ran it because it is
    // #[cfg(target_os = "macos")].
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "autostart-temp-db"

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            storage = dir.path().join("snapshots").display(),
            workspace = dir.path().join("workspace").display(),
        ),
    )
    .unwrap();
    let _guard = DaemonGuard::new(&db_path);

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let plist = nestweaver_daemon::launchd_plist_path(&instance_id);
    assert!(
        !plist.exists(),
        "unique temp instance must start without a plist"
    );

    let mut start = normal_daemon_cmd();
    start
        .args([
            "daemon",
            "--db",
            &db_path.display().to_string(),
            "start",
            "--idle-timeout",
            "30",
            "--config",
            &config_path.display().to_string(),
        ])
        .assert()
        .success();

    let socket = nestweaver_daemon::socket_path(&instance_id);
    wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || stop_daemon_noting_failure(&db_path),
    )
    .expect("temporary daemon child must accept connections");

    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("live temp daemon must own a pidfile")
        .trim()
        .parse()
        .expect("pidfile must contain a PID");
    let command = process_command(pid);
    assert!(command.contains(" daemon "), "{command}");
    assert!(command.contains(" run "), "{command}");
    assert!(command.contains("--idle-timeout 30"), "{command}");
    assert!(
        command.contains(&config_path.display().to_string()),
        "{command}"
    );
    assert!(
        !plist.exists(),
        "temporary daemon start must not create a persistent launch agent"
    );

    let mut stop = normal_daemon_cmd();
    stop.args(["daemon", "--db", &db_path.display().to_string(), "stop"])
        .assert()
        .success();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while (pidfile.exists() || socket.exists()) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!pidfile.exists(), "clean stop must retire the pidfile");
    assert!(!socket.exists(), "clean stop must retire the socket");
    assert!(!plist.exists(), "cleanup must leave no launch agent");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_temp_start_leaves_a_slow_booting_child_running() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("slow-boot.lbug");
    let _guard = DaemonGuard::new(&db_path);
    let started = std::time::Instant::now();
    let mut command = daemon_action_cmd(&db_path, "start");
    command
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "2")
        .env("NESTWEAVER_TEST_BOOT_DELAY_MS", "8000")
        .arg("--idle-timeout")
        .arg("30");
    let result = command.timeout(Duration::from_secs(12)).assert().failure();
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    assert!(started.elapsed() < Duration::from_secs(7), "{stderr}");
    assert!(stderr.contains("left running"), "{stderr}");
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pid: i32 = std::fs::read_to_string(nestweaver_daemon::pidfile_path(&instance_id))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "owned child must still be alive"
    );
    assert!(stderr.contains(&format!("PID {pid}")), "{stderr}");
    assert!(
        wait_until(Duration::from_secs(20), || {
            let output = daemon_action_cmd(&db_path, "status")
                .arg("--json")
                .output()
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&output.stdout)
                .is_ok_and(|status| status["state"] == "running")
        }),
        "slow child should become healthy"
    );
    daemon_action_cmd(&db_path, "stop").assert().success();
}

#[cfg(target_os = "macos")]
#[test]
fn macos_temp_start_reports_child_failure_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let blocked_parent = dir.path().join("not-a-directory");
    std::fs::write(&blocked_parent, "regular file").unwrap();
    let db_path = blocked_parent.join("test.lbug");
    // No DaemonGuard: the parent is a file, so no daemon can start here, and a
    // checked `daemon stop` against it is refused (nw-1043).

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    let plist = nestweaver_daemon::launchd_plist_path(&instance_id);
    let started = std::time::Instant::now();

    let mut command = normal_daemon_cmd();
    command.args([
        "daemon",
        "--db",
        &db_path.display().to_string(),
        "start",
        "--idle-timeout",
        "30",
    ]);
    let assert = command.timeout(Duration::from_secs(30)).assert().failure();
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);

    assert!(
        elapsed < Duration::from_secs(30),
        "child exit must preempt the 60s health timeout (elapsed {elapsed:?}):\n{stderr}"
    );
    assert!(
        stderr.contains("exited before becoming healthy"),
        "startup error must report the child exit:\n{stderr}"
    );
    assert!(
        stderr.contains(&db_path.display().to_string()),
        "startup error must identify the failed database:\n{stderr}"
    );
    assert!(!pidfile.exists(), "failed child must retire its pidfile");
    assert!(!socket.exists(), "failed child must leave no socket");
    assert!(!plist.exists(), "temp startup must leave no plist");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_autostart_normal_db_is_owned_by_launchd() {
    let repo_dir = tempfile::tempdir().unwrap();
    write_test_repo(repo_dir.path());

    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let root = dirs::home_dir()
        .expect("macOS test requires a home directory")
        .join("Library")
        .join("Caches")
        .join("io.kehl.nestweaver-tests")
        .join(format!("{unique} & < > \" '"));
    let db_path = root.join("brain.lbug");
    std::fs::create_dir_all(&root).unwrap();
    let guard = LaunchdTestGuard::new(&db_path, &root);
    create_db(repo_dir.path(), &db_path);

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let label = nestweaver_daemon::lifecycle::launchd_label(&instance_id);
    let plist = nestweaver_daemon::launchd_plist_path(&instance_id);
    assert!(
        !plist.exists(),
        "unique instance must begin without a plist"
    );

    // A normal command exercises client autostart rather than an explicit
    // `daemon start`; the client must leave macOS ownership to launchd.
    let autostart = normal_daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.path().display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .expect("normal index command must run");
    if !autostart.status.success() {
        let log_path = nestweaver_daemon::log_path(&instance_id);
        let log = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|error| format!("<could not read {}: {error}>", log_path.display()));
        panic!(
            "normal command failed to autostart launchd daemon\nstderr:\n{}\nlog:\n{}",
            String::from_utf8_lossy(&autostart.stderr),
            log
        );
    }

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let health = runtime
        .block_on(nestweaver_client::DaemonClient::wait_healthy(
            &db_path,
            Duration::from_secs(60),
        ))
        .expect("launchd-owned daemon must serve health");
    assert!(health.pid > 0, "health must report the daemon PID");
    assert!(
        plist.exists(),
        "persistent autostart must install its plist"
    );

    let uid = unsafe { libc::getuid() };
    let launchctl = StdCommand::new("launchctl")
        .args(["print", &format!("gui/{uid}/{label}")])
        .output()
        .expect("launchctl must inspect the test agent");
    assert!(
        launchctl.status.success(),
        "launchd label {label} was not loaded: {}",
        String::from_utf8_lossy(&launchctl.stderr)
    );
    let launchctl_output = String::from_utf8_lossy(&launchctl.stdout);
    assert!(
        launchctl_output.contains(&format!("pid = {}", health.pid)),
        "launchd label {label} does not own health PID {}:\n{launchctl_output}",
        health.pid
    );
    let command = process_command(health.pid as i32);
    assert!(command.contains(" daemon "), "{command}");
    assert!(command.contains(" run"), "{command}");

    guard.cleanup();
    assert!(
        !nestweaver_daemon::launchd::is_running(&instance_id),
        "cleanup must boot out {label}"
    );
    assert!(!plist.exists(), "cleanup must remove the test plist");
    assert!(!root.exists(), "cleanup must remove the test database");
    assert!(
        !nestweaver_daemon::pidfile_path(&instance_id).exists(),
        "cleanup must remove the pidfile"
    );
    assert!(
        !nestweaver_daemon::socket_path(&instance_id).exists(),
        "cleanup must remove the socket"
    );
}

#[test]
fn daemon_auto_start() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("autostart").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Run index WITHOUT NESTWEAVER_NO_DAEMON. Should auto-start the daemon.
    index_via_daemon(&repo_dir, &db_path);

    // Wait for daemon socket to appear.
    std::thread::sleep(Duration::from_secs(5));

    // Verify daemon is running.
    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("running").and(contains("PID")));
}

#[test]
fn daemon_index_and_query() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("iq").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start daemon.
    start_daemon(&db_path);

    // Index through the daemon.
    index_via_daemon(&repo_dir, &db_path);

    // Query via MCP brain_status and check repo count.
    let mcp_output = mcp_tool_call(&db_path, "brain_status", serde_json::json!({}));

    // The MCP output contains line-delimited JSON responses.
    // Find the response with id=2 (our tools/call).
    let tool_response = mcp_output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v.get("id") == Some(&serde_json::json!(2)))
        .expect("should find tools/call response (id=2)");

    // Verify the result contains repo information.
    let result = &tool_response["result"];
    assert!(
        !result.is_null(),
        "brain_status result should not be null; got: {tool_response}"
    );

    // The structuredContent should mention repos.
    let result_str = serde_json::to_string(result).unwrap();
    assert!(
        result_str.contains("repo") || result_str.contains("Repo"),
        "brain_status should mention repos; got: {result_str}"
    );
}

#[test]
fn daemon_mcp_argument_validation_matches_direct_and_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("validation").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let original_pid = std::fs::read_to_string(&pidfile)
        .expect("daemon must have a pidfile")
        .trim()
        .parse::<i32>()
        .expect("daemon pidfile must contain a pid");

    let tool_response = |output: &str| {
        output
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value.get("id") == Some(&serde_json::json!(2)))
            .unwrap_or_else(|| panic!("tools/call response missing from: {output}"))
    };
    let assert_daemon_unchanged = || {
        let current_pid = std::fs::read_to_string(&pidfile)
            .expect("validation calls must not remove the daemon pidfile")
            .trim()
            .parse::<i32>()
            .expect("daemon pidfile must remain valid");
        assert_eq!(
            current_pid, original_pid,
            "validation calls must not crash or restart the daemon"
        );
        assert!(
            nestweaver_client::autostart::is_process_alive(current_pid),
            "daemon must remain alive after validation calls"
        );
    };

    let invalid_calls = [
        ("brain_search", serde_json::json!({ "query": 17 }), "/query"),
        (
            "blast_radius",
            serde_json::json!({ "changed_files": "src/lib.rs" }),
            "/changed_files",
        ),
        (
            "read_symbols",
            serde_json::json!({ "targets": [17] }),
            "/targets/0",
        ),
    ];
    let valid_alias_calls = [
        (
            "read_symbols",
            serde_json::json!({ "uids_or_fqns": ["greet"] }),
        ),
        ("regex_search", serde_json::json!({ "query": "greet" })),
        (
            "detect_changes",
            serde_json::json!({ "files": ["main.js"] }),
        ),
    ];

    for (mode_name, mode) in [("direct", McpMode::Direct), ("daemon", McpMode::Daemon)] {
        for (name, arguments, instance_path) in &invalid_calls {
            let output = mcp_tool_call_in_mode(&db_path, name, arguments.clone(), mode);
            let response = tool_response(&output);
            assert!(
                response.get("error").is_none(),
                "{mode_name} {name} must succeed at JSON-RPC level: {response}"
            );
            assert_eq!(
                response["result"]["isError"],
                serde_json::json!(true),
                "{mode_name} {name} must return an MCP tool error: {response}"
            );
            let result = response["result"].to_string();
            assert!(
                result.contains("invalid arguments for tool"),
                "{mode_name} {name} must report schema validation: {result}"
            );
            assert!(
                result.contains(instance_path),
                "{mode_name} {name} must identify {instance_path}: {result}"
            );
            assert_daemon_unchanged();
        }

        for (name, arguments) in &valid_alias_calls {
            let output = mcp_tool_call_in_mode(&db_path, name, arguments.clone(), mode);
            let response = tool_response(&output);
            assert!(
                response.get("error").is_none(),
                "{mode_name} alias call for {name} must succeed at JSON-RPC level: {response}"
            );
            assert_eq!(
                response["result"]["isError"],
                serde_json::json!(false),
                "{mode_name} legacy alias for {name} must reach the handler: {response}"
            );
            assert_daemon_unchanged();
        }
    }
}

#[test]
fn daemon_mcp_trust_and_count_contracts_match_direct_and_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("trust-counts").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[
            (
                "src/root.js",
                "export function impacttarget() { return 1; }",
            ),
            (
                "src/callers.js",
                r#"
import { impacttarget } from "./root.js";
export function transportcountneedle_one() { return impacttarget(); }
export function transportcountneedle_two() { return impacttarget(); }
export function transportcountneedle_three() { return impacttarget(); }
"#,
            ),
        ],
    );
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let structured_content = |output: &str| {
        let response = output
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value.get("id") == Some(&serde_json::json!(2)))
            .unwrap_or_else(|| panic!("tools/call response missing from: {output}"));
        assert_eq!(
            response["result"]["isError"],
            serde_json::json!(false),
            "tool call must succeed: {response}"
        );
        response["result"]["structuredContent"].clone()
    };

    for (mode_name, mode) in [("direct", McpMode::Direct), ("daemon", McpMode::Daemon)] {
        let detect = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "detect_changes",
            serde_json::json!({ "changed_files": ["src/new.rs"] }),
            mode,
        ));
        assert_eq!(
            detect["status"],
            serde_json::json!("partial"),
            "{mode_name} detect_changes must mark an unassessed source partial: {detect}"
        );
        assert_eq!(
            detect["gate_state"],
            serde_json::json!("degraded-unknown"),
            "{mode_name} detect_changes must not report a green gate: {detect}"
        );

        let blast_unknown = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "blast_radius",
            serde_json::json!({ "changed_files": ["src/new.rs"] }),
            mode,
        ));
        assert_eq!(
            blast_unknown["status"],
            serde_json::json!("partial"),
            "{mode_name} blast_radius must mark an unassessed source partial: {blast_unknown}"
        );
        assert_eq!(
            blast_unknown["gate_state"],
            serde_json::json!("degraded-unknown"),
            "{mode_name} blast_radius must not report a green gate: {blast_unknown}"
        );

        let affected_tests = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "affected_tests",
            serde_json::json!({ "changed_files": ["src/new.rs"] }),
            mode,
        ));
        assert_eq!(
            affected_tests["status"],
            serde_json::json!("partial"),
            "{mode_name} affected_tests must mark an unassessed source partial: {affected_tests}"
        );
        assert_eq!(
            affected_tests["recommendation"],
            serde_json::json!("run-full-suite"),
            "{mode_name} affected_tests must widen a degraded selection: {affected_tests}"
        );

        let search_small = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "brain_search",
            serde_json::json!({ "query": "transportcountneedle", "limit": 1 }),
            mode,
        ));
        let search_large = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "brain_search",
            serde_json::json!({ "query": "transportcountneedle", "limit": 20 }),
            mode,
        ));
        assert_eq!(
            search_small["total_matches"], search_large["total_matches"],
            "{mode_name} search total must be independent of the display limit"
        );
        assert_eq!(
            search_small["total_matches_relation"],
            serde_json::json!("eq"),
            "{mode_name} fixture search should have an exact total: {search_small}"
        );
        assert_eq!(
            search_small["total_matches"],
            serde_json::json!(3),
            "{mode_name} fixture should produce exactly three search matches: {search_small}"
        );
        assert_eq!(
            search_small["returned_matches"],
            serde_json::json!(1),
            "{mode_name} small search should return one row: {search_small}"
        );
        assert_eq!(
            search_large["returned_matches"],
            serde_json::json!(3),
            "{mode_name} large search should return all three matches: {search_large}"
        );

        let blast_small = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "blast_radius",
            serde_json::json!({ "changed_files": ["src/root.js"], "limit": 1 }),
            mode,
        ));
        let blast_large = structured_content(&mcp_tool_call_in_mode(
            &db_path,
            "blast_radius",
            serde_json::json!({ "changed_files": ["src/root.js"], "limit": 20 }),
            mode,
        ));
        assert_eq!(
            blast_small["affected_symbol_count"], blast_large["affected_symbol_count"],
            "{mode_name} blast total must be independent of the display limit"
        );
        assert_eq!(
            blast_small["affected_symbol_count"],
            serde_json::json!(3),
            "{mode_name} fixture should produce exactly three affected symbols: {blast_small}"
        );
        assert_eq!(
            blast_small["returned_affected_symbol_count"],
            serde_json::json!(1),
            "{mode_name} small blast should return one affected symbol: {blast_small}"
        );
        assert_eq!(
            blast_large["returned_affected_symbol_count"],
            serde_json::json!(3),
            "{mode_name} large blast should return all three affected symbols: {blast_large}"
        );
    }
}

/// Minimal HTTP/1.0 GET against the loopback UI port. Returns the status
/// code and the raw response text, or `None` when nothing is listening.
fn ui_http_get(port: u16, path: &str) -> Option<(u16, String)> {
    use std::io::{Read, Write};

    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status: u16 = text.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, text))
}

/// Poll `probe` until it returns true or the deadline elapses.
fn wait_until(deadline: Duration, mut probe: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < deadline {
        if probe() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// Guard that SIGINTs (then SIGKILLs) the UI child on drop, so no test
/// failure path leaks a process holding a port.
struct UiChildGuard(std::process::Child);

impl UiChildGuard {
    fn is_alive(&mut self) -> bool {
        self.0.try_wait().ok().flatten().is_none()
    }

    /// SIGINT and wait for a graceful exit (SIGKILL as the last resort).
    fn stop(mut self) {
        let _ = unsafe { libc::kill(self.0.id() as i32, libc::SIGINT) };
        for _ in 0..25 {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = self.0.kill();
    }
}

impl Drop for UiChildGuard {
    fn drop(&mut self) {
        let _ = unsafe { libc::kill(self.0.id() as i32, libc::SIGINT) };
        for _ in 0..25 {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = self.0.kill();
    }
}

/// Spawn `nestweaver ui --no-open --port <port> --db <db>` with the daemon
/// path enabled, stderr captured to `stderr_file` for log assertions (a
/// silent failure is half of the defect these tests pin down).
fn spawn_ui(db_path: &Path, port: u16, stderr_file: std::fs::File) -> UiChildGuard {
    let ui = StdCommand::new(bin_path())
        .args([
            "ui",
            "--no-open",
            "--port",
            &port.to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_DAEMON_PIDFILE_LOCK_HELD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("failed to spawn nestweaver ui");
    UiChildGuard(ui)
}

/// SIGKILL the daemon for this DB via its pidfile; returns the killed PID.
fn sigkill_daemon(db_path: &Path) -> i32 {
    let instance_id = nestweaver_daemon::instance_id_from_db_path(db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("pidfile should exist")
        .trim()
        .parse()
        .expect("pidfile should contain a PID");
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    pid
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Reproduction for the UI/daemon outage defect: a running `ui` must keep
/// its port answering across a daemon outage — degraded while the daemon is
/// down, full service again once the daemon returns, with no app restart —
/// and must log the failure instead of surviving silently with a dead port.
#[test]
fn ui_survives_daemon_outage_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("ui-outage").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let port = free_port();
    let ui_stderr = std::fs::File::create(dir.path().join("ui-stderr.log")).unwrap();
    let mut ui = spawn_ui(&db_path, port, ui_stderr);

    // 1. Full service while the daemon is up.
    assert!(
        wait_until(Duration::from_secs(60), || {
            matches!(ui_http_get(port, "/api/v1/health"), Some((200, _)))
        }),
        "UI never reached http=200 with the daemon up"
    );

    // 2. Kill the daemon with SIGKILL.
    sigkill_daemon(&db_path);

    // 3. The port must keep answering with a degraded page that names the
    //    daemon outage — never listening-dead-but-alive.
    assert!(
        wait_until(Duration::from_secs(30), || {
            match ui_http_get(port, "/") {
                Some((status, body)) => status == 503 && body.to_lowercase().contains("daemon"),
                None => false,
            }
        }),
        "after killing the daemon the UI port must serve a degraded page \
         (503 naming the daemon outage), not a dead socket"
    );
    assert!(
        ui.is_alive(),
        "the UI process must survive the daemon outage"
    );

    // 3b. The failure must be logged, not silent.
    let stderr_log = std::fs::read_to_string(dir.path().join("ui-stderr.log")).unwrap();
    assert!(
        stderr_log.to_lowercase().contains("daemon")
            && (stderr_log.contains("error")
                || stderr_log.to_lowercase().contains("down")
                || stderr_log.to_lowercase().contains("lost")),
        "the daemon outage must be logged at error level with its cause; got:\n{stderr_log}"
    );

    // 4. Restore the daemon: full service must resume with no app restart.
    start_daemon(&db_path);
    assert!(
        wait_until(Duration::from_secs(60), || {
            matches!(ui_http_get(port, "/api/v1/health"), Some((200, _)))
        }),
        "restoring the daemon must restore full UI service without an app restart"
    );
    assert!(
        ui.is_alive(),
        "the UI process must still be the original one (no restart)"
    );
}

#[test]
fn ui_outage_ends_when_replacement_enables_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let port = free_port();
    let stderr_path = dir.path().join("ui-stderr.log");
    let mut ui = spawn_ui(&db_path, port, std::fs::File::create(&stderr_path).unwrap());
    assert!(wait_until(Duration::from_secs(60), || matches!(
        ui_http_get(port, "/api/v1/health"),
        Some((200, _))
    )));

    sigkill_daemon(&db_path);
    assert!(wait_until(Duration::from_secs(30), || matches!(
        ui_http_get(port, "/"),
        Some((503, _))
    )));

    let config = dir.path().join("replacement.toml");
    write_ui_authorization_config(dir.path(), &config, "project_rules");
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config)
        .assert()
        .success();

    assert!(wait_until(Duration::from_secs(20), || ui
        .0
        .try_wait()
        .unwrap()
        .is_some()));
    assert!(!ui.0.try_wait().unwrap().unwrap().success());
    assert!(ui_http_get(port, "/").is_none());
    let stderr = std::fs::read_to_string(&stderr_path).unwrap();
    assert!(
        stderr.contains("allow_unrestricted_loopback_ui"),
        "{stderr}"
    );
}

/// While the UI is degraded on its port, a SECOND `ui` command binding the
/// daemon to a DIFFERENT port must not be reported as recovery: the
/// degraded page stays, the log names the port the daemon actually serves,
/// and once the other UI exits the original port recovers for real.
#[test]
fn ui_different_port_ui_during_outage_stays_degraded_then_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("ui-outage-mismatch").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let port_a = free_port();
    let port_b = free_port();
    let ui_a_stderr = std::fs::File::create(dir.path().join("ui-a-stderr.log")).unwrap();
    let mut ui_a = spawn_ui(&db_path, port_a, ui_a_stderr);

    assert!(
        wait_until(Duration::from_secs(60), || {
            matches!(ui_http_get(port_a, "/api/v1/health"), Some((200, _)))
        }),
        "UI on :{port_a} never reached http=200 with the daemon up"
    );

    // Kill the daemon; :port_a goes degraded.
    sigkill_daemon(&db_path);
    assert!(
        wait_until(Duration::from_secs(30), || {
            matches!(ui_http_get(port_a, "/"), Some((503, _)))
        }),
        "after killing the daemon :{port_a} must serve the degraded page"
    );

    // Freeze ui_a's supervision so a second `ui` deterministically wins the
    // race to the restored daemon (its degraded server keeps the port bound
    // while stopped; only accept() stalls).
    let ui_a_pid = ui_a.0.id() as i32;
    unsafe {
        libc::kill(ui_a_pid, libc::SIGSTOP);
    }
    start_daemon(&db_path);
    let ui_b_stderr = std::fs::File::create(dir.path().join("ui-b-stderr.log")).unwrap();
    let ui_b = spawn_ui(&db_path, port_b, ui_b_stderr);
    assert!(
        wait_until(Duration::from_secs(60), || {
            matches!(ui_http_get(port_b, "/api/v1/health"), Some((200, _)))
        }),
        "second UI on :{port_b} never reached http=200"
    );

    // Unfreeze: the next poll must discover the daemon serving :port_b and
    // keep :port_a degraded, honestly — never claim "resumed" on :port_a.
    unsafe {
        libc::kill(ui_a_pid, libc::SIGCONT);
    }
    assert!(
        wait_until(Duration::from_secs(30), || {
            let log =
                std::fs::read_to_string(dir.path().join("ui-a-stderr.log")).unwrap_or_default();
            log.contains(&format!("http://127.0.0.1:{port_b}")) && log.contains("stays degraded")
        }),
        "ui_a must log that the daemon serves :{port_b} and that :{port_a} stays degraded"
    );
    assert!(
        matches!(ui_http_get(port_a, "/"), Some((503, _))),
        ":{port_a} must still serve the degraded page while the daemon serves :{port_b}"
    );
    assert!(ui_a.is_alive(), "ui_a must survive the mismatch");

    // Stop the second UI: its stop_ui releases the daemon's UI on :port_b.
    // The original UI's port must now recover for real.
    ui_b.stop();
    assert!(
        wait_until(Duration::from_secs(60), || {
            matches!(ui_http_get(port_a, "/api/v1/health"), Some((200, _)))
        }),
        ":{port_a} must recover once the daemon no longer serves :{port_b}"
    );
    assert!(
        ui_a.is_alive(),
        "ui_a must still be the original process (no restart)"
    );
}

/// FIXTURE ADEQUACY for the two tests below. `NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS`
/// only shortens the WINDOW nw-088 leg (2)'s heuristic uses — it must not,
/// on its own, make a temp-path daemon die for some unrelated reason (a
/// crash, a port clash) that would make either test pass or fail for the
/// wrong reason. A plain one-shot command (`daemon status`, which issues one
/// RPC and exits — no `ui`, no long-running declaration) autostarting a
/// daemon against a temp-shaped `--db` and then going idle must still see
/// that daemon self-terminate within the shortened window: proof this
/// harness can genuinely exhibit the mechanism under test, on the SAME env
/// var and the SAME temp-path shape the `ui` test below reuses.
#[test]
fn one_shot_ephemeral_daemon_still_dies_within_the_shortened_idle_window() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    // `dir` is already under the OS temp root, so `db_path` is temp-shaped —
    // the exact `is_temp_db_path` branch this whole leg is about.
    let db_path = dir.path().join("oneshot-ephemeral").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);

    // A one-shot, daemon-routed command: connects (autostarting the daemon
    // with today's OneShot ephemeral idle-timeout), issues one RPC, exits.
    // Nothing after this holds the daemon open.
    StdCommand::new(bin_path())
        .args(["daemon", "--db", &db_path.display().to_string(), "status"])
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "3")
        .output()
        .expect("failed to run nestweaver daemon status");

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    assert!(
        wait_until(Duration::from_secs(10), || {
            std::os::unix::net::UnixStream::connect(&socket).is_err()
        }),
        "fixture-adequacy check: a one-shot command's autostarted daemon over \
         a temp-shaped --db must still self-terminate within the shortened \
         ephemeral idle window — if it does not, the test below proves \
         nothing about `ui`'s fix specifically"
    );
}

/// nw-088 leg (2) FOLLOW-UP (this fix). Reproduced three times by the manual
/// regression pass, confirmed with `ps aux`: `nestweaver ui --db <path under
/// /tmp>` autostarts its daemon with the SAME shortened ephemeral
/// idle-timeout a one-shot command against the same path correctly gets
/// (previous test), and the daemon self-terminates out from under the live
/// UI session ~55-100s later in production — every daemon-routed endpoint
/// (`/api/v1/search`, `/api/v1/symbol/{uid}`, `/api/v1/brain/context`,
/// `/api/v1/events`) then 503s until the operator restarts it by hand.
///
/// Measured with a REAL timed run against the daemon `ui` actually
/// autostarts — `NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS` only shortens the
/// window from production's 60s to a few seconds so this does not need to
/// sleep for a minute+; nothing about the autostart/idle-timeout mechanism
/// itself is mocked or bypassed.
#[test]
fn ui_autostarted_daemon_survives_past_the_ephemeral_idle_window() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("ui-ephemeral").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);

    let port = free_port();
    let ui_stderr = std::fs::File::create(dir.path().join("ui-stderr.log")).unwrap();
    let ui = StdCommand::new(bin_path())
        .args([
            "ui",
            "--no-open",
            "--port",
            &port.to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_DAEMON_PIDFILE_LOCK_HELD")
        .env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "3")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(ui_stderr))
        .spawn()
        .expect("failed to spawn nestweaver ui");
    let mut ui = UiChildGuard(ui);

    assert!(
        wait_until(Duration::from_secs(60), || {
            matches!(ui_http_get(port, "/api/v1/health"), Some((200, _)))
        }),
        "UI never reached http=200 with the daemon up"
    );

    // Sit idle well past the shortened window (3s) — long enough that the
    // fixture-adequacy test above proves a one-shot daemon would already be
    // dead several times over.
    std::thread::sleep(Duration::from_secs(10));

    assert!(
        matches!(ui_http_get(port, "/api/v1/health"), Some((200, _))),
        "a live `ui` session must survive well past the ephemeral idle \
         window — declaring itself long-running must keep its autostarted \
         daemon's normal idle-timeout budget, not the shortened one"
    );
    assert!(ui.is_alive(), "the UI process itself must still be running");

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    assert!(
        std::os::unix::net::UnixStream::connect(&socket).is_ok(),
        "the backing daemon must still be accepting connections, not just \
         the UI's own HTTP port"
    );
}

#[test]
fn daemon_crash_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("crash").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start daemon.
    start_daemon(&db_path);

    // Read PID from pidfile and kill with SIGKILL.
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let pid_str = std::fs::read_to_string(&pidfile).expect("pidfile should exist");
    let pid: i32 = pid_str
        .trim()
        .parse()
        .expect("pidfile should contain a PID");

    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }

    std::thread::sleep(Duration::from_secs(1));

    // Verify the old daemon is dead.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "daemon should be dead after SIGKILL");

    // Run another index command (without NESTWEAVER_NO_DAEMON).
    // Should auto-restart the daemon and succeed.
    index_via_daemon(&repo_dir, &db_path);

    // Wait for auto-start.
    std::thread::sleep(Duration::from_secs(5));

    // Daemon should be running again.
    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("running").and(contains("PID")));
}

/// Run `brain status --json` through the normal (daemon) path and return the
/// parsed stdout document plus captured stderr.
fn brain_status_json_via_daemon(db_path: &Path) -> (serde_json::Value, String) {
    let output = daemon_cmd()
        .env_remove("NESTWEAVER_UPSTREAM")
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
        output.status.success(),
        "brain status --json failed: {output:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("brain status stdout is not JSON: {error}\n{stdout}"));
    (value, String::from_utf8_lossy(&output.stderr).into_owned())
}

fn current_brain_status_json_via_daemon(db_path: &Path) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    loop {
        let (value, _) = brain_status_json_via_daemon(db_path);
        if status_observation::is_current(&value) {
            return value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon status did not provide a current observation: {value}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// After `rm -f daemon.pid` under a live daemon, an ordinary read must still
/// reach THAT daemon — proven by the daemon-side `requests_served` witness
/// counter advancing, not by output equality — with no direct-path fallback
/// warning on stderr.
#[test]
fn brain_status_adopts_the_incumbent_daemon_after_pidfile_unlink() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("adopt").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("pidfile should exist")
        .trim()
        .parse()
        .expect("pidfile should contain a PID");

    // The incident: the pidfile is unlinked under the live daemon.
    std::fs::remove_file(&pidfile).unwrap();

    let (first, first_stderr) = brain_status_json_via_daemon(&db_path);
    let (second, second_stderr) = brain_status_json_via_daemon(&db_path);

    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "the incumbent daemon must still be alive after two reads"
    );
    for stderr in [&first_stderr, &second_stderr] {
        assert!(
            !stderr.contains("direct path"),
            "the read must NOT fall back to the disclosed direct path:\n{stderr}"
        );
    }
    let served_first = first["cache"]["requests_served"]
        .as_u64()
        .expect("a daemon-served status carries the requests_served witness counter");
    let served_second = second["cache"]["requests_served"]
        .as_u64()
        .expect("a daemon-served status carries the requests_served witness counter");
    assert!(
        served_second > served_first,
        "the daemon-side witness counter must advance across two reads \
         ({served_first} -> {served_second}) — proof the answers came from the daemon"
    );
    assert!(
        second["embedding_status"].is_object(),
        "embedding_status must be a real object when the daemon answers: {second}"
    );
    assert_daemon_status_degradation_is_exactly_semantic_state(&second);
}

/// The other side of the anti-impersonation gate: a rogue process squatting
/// on the instance socket with NO daemon behind it is never adopted. Package A
/// fail-closes rather than answering from a second store owner after the
/// health timeout.
#[test]
fn brain_status_behind_a_rogue_socket_listener_refuses_direct_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("rogue").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    // No daemon anywhere. A rogue listener squats on the instance socket.
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let runtime = nestweaver_daemon::lifecycle::runtime_dir(&instance_id);
    std::fs::create_dir_all(&runtime).unwrap();
    let socket = nestweaver_daemon::socket_path(&instance_id);
    let rogue = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    let output = daemon_cmd()
        .env_remove("NESTWEAVER_UPSTREAM")
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "2")
        .args([
            "brain",
            "status",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    drop(rogue);
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_dir_all(&runtime);

    assert!(
        !output.status.success(),
        "a rogue socket must not be answered by a silent direct fallback: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing direct fallback"),
        "the refusal must name the closed fallback: {stderr}"
    );
}

/// `brain status --json` must emit the SAME top-level schema whether the
/// daemon or the disclosed direct path answers, so a `2>/dev/null` consumer
/// cannot silently receive a different document.
#[test]
fn brain_status_json_schema_parity_between_daemon_and_direct_paths() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("parity").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let (served, _) = brain_status_json_via_daemon(&db_path);

    let output = no_daemon_cmd()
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
        output.status.success(),
        "direct brain status --json failed: {output:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let direct: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("direct brain status stdout is not JSON: {error}\n{stdout}")
    });

    let key_set = |value: &serde_json::Value| {
        value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<String>>()
    };
    let served_keys = key_set(&served);
    let direct_keys = key_set(&direct);
    assert_eq!(
        served_keys,
        direct_keys,
        "top-level schema must be identical across paths\n  only in daemon: {:?}\n  only in direct: {:?}",
        served_keys.difference(&direct_keys).collect::<Vec<_>>(),
        direct_keys.difference(&served_keys).collect::<Vec<_>>(),
    );

    // The direct answer discloses the bypass and keeps file-derived fields.
    assert_eq!(
        direct["degraded_components"],
        serde_json::json!(["daemon_runtime"])
    );
    assert!(direct["embedding_status"].is_null());
    assert!(direct["index_publication"].is_object());
    assert!(direct.get("warnings").is_some());
    // The daemon answer is not degraded by transport; semantic availability is
    // disclosed from its own embedder state and nothing else.
    assert!(served["embedding_status"].is_object());
    assert_daemon_status_degradation_is_exactly_semantic_state(&served);
}

/// A daemon-served `brain status` is never degraded by transport, and it lists
/// `semantic` exactly when its own `embedding_status.state` means semantic
/// retrieval cannot be served (nw-474). Test machines may or may not have a
/// model cache — Linux CI reports `failed`, a macOS runner `loading` — so the
/// assertion is keyed on the reported state rather than pinned to `[]`, and it
/// checks BOTH directions so dropping the disclosure (or adding it
/// unconditionally) still fails.
fn assert_daemon_status_degradation_is_exactly_semantic_state(status: &serde_json::Value) {
    let components: Vec<&str> = status["degraded_components"]
        .as_array()
        .unwrap_or_else(|| panic!("degraded_components must be an array: {status}"))
        .iter()
        .map(|c| c.as_str().expect("component names are strings"))
        .collect();
    assert!(
        !components.contains(&"daemon_runtime"),
        "a daemon-served answer must not claim the daemon bypass: {status}"
    );
    let state = status["embedding_status"]["state"]
        .as_str()
        .unwrap_or_else(|| panic!("daemon status must report embedding_status.state: {status}"));
    // Mirrors the daemon's rule: only a `ready` runtime (shown as `embedding`
    // while a pass runs) hands ranked tools a model.
    let semantic_unavailable = !matches!(state, "ready" | "embedding");
    assert_eq!(
        components.contains(&"semantic"),
        semantic_unavailable,
        "`semantic` must be listed iff the embedder state ({state}) cannot serve it: {status}"
    );
    assert!(
        components.iter().all(|c| *c == "semantic"),
        "no other degradation is expected on a healthy scratch daemon: {status}"
    );
}

/// A configless `daemon start` must REUSE the last configuration that reached
/// readiness instead of silently resetting to compiled defaults.
///
/// This is the boundary invariant. Before it, "preserve config across cold
/// starts" was a property of the client-side autostart wrapper only: the
/// desktop app issues a bare `daemon start`, so it booted a compiled-defaults
/// daemon whose `data_instance_id` collapsed to the database-path hash.
/// Project-scoped queries then returned nothing while plain search still looked
/// fine — a silent failure reported as success.
///
/// Reset stays available, but only as an explicit `--reset`.
#[cfg(target_os = "linux")]
#[test]
fn daemon_configless_start_reuses_persisted_config_intent_until_reset() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("intent-boundary").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);

    let config = dir.path().join("pinned.toml");
    std::fs::write(
        &config,
        format!(
            r#"
instance_id = "intent-boundary"
repos = []

[snapshot_storage]
backend = "local"
path = "{}"

[workspace]
backend = "local"
path = "{}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
            dir.path().join("snapshots").display(),
            dir.path().join("workspace").display()
        ),
    )
    .unwrap();
    let canonical = std::fs::canonicalize(&config).unwrap();

    let status = || {
        let output = daemon_action_cmd(&db_path, "status").output().unwrap();
        assert!(output.status.success(), "status failed: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let intent_record = nestweaver_daemon::lifecycle::last_successful_config_path(&db_path);

    // Establish the intent: one configured start that reaches readiness.
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config)
        .assert()
        .success();
    assert!(
        status().contains(&format!("Config: {}", canonical.display())),
        "configured start must report its config"
    );
    assert!(
        intent_record.exists(),
        "a configured start that reached readiness must persist its intent"
    );
    stop_daemon(&db_path);

    // The regression this item exists to fix: a bare start — exactly what the
    // desktop app issues — must come back configured, not defaulted.
    daemon_action_cmd(&db_path, "start").assert().success();
    assert!(
        status().contains(&format!("Config: {}", canonical.display())),
        "a configless start must reuse persisted intent rather than reset to \
         compiled defaults — got: {}",
        status()
    );
    stop_daemon(&db_path);

    // Reset remains possible, but only when asked for explicitly.
    daemon_action_cmd(&db_path, "start")
        .arg("--reset")
        .assert()
        .success();
    let after_reset = status();
    assert!(
        !after_reset.contains(&format!("Config: {}", canonical.display())),
        "--reset must drop the pinned config — got: {after_reset}"
    );
    assert!(
        !intent_record.exists(),
        "--reset must discard the persisted intent record"
    );
    stop_daemon(&db_path);

    // And the reset must STICK. With the record gone there is nothing left to
    // honor, so the next bare start stays on compiled defaults rather than
    // resurrecting the old config.
    daemon_action_cmd(&db_path, "start").assert().success();
    assert!(
        !status().contains(&format!("Config: {}", canonical.display())),
        "a reset must not be undone by the next configless start"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_restart_preserves_and_overrides_live_effective_config_without_early_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("restart-config").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Config continuity\n").unwrap();
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);

    let write_config = |name: &str, instance_id: &str| {
        let path = dir.path().join(name);
        std::fs::write(
            &path,
            format!(
                r#"
instance_id = "{instance_id}"
repos = []

[snapshot_storage]
backend = "local"
path = "{}"

[workspace]
backend = "local"
path = "{}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
"#,
                dir.path()
                    .join(format!("{instance_id}-snapshots"))
                    .display(),
                dir.path()
                    .join(format!("{instance_id}-workspace"))
                    .display(),
            ),
        )
        .unwrap();
        path
    };
    let config_a = write_config("a.toml", "restart-a");
    let config_b = write_config("b.toml", "restart-b");
    let canonical_a = std::fs::canonicalize(&config_a).unwrap();
    let canonical_b = std::fs::canonicalize(&config_b).unwrap();
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let read_pid = || {
        std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap()
    };
    let status = || {
        let output = daemon_action_cmd(&db_path, "status").output().unwrap();
        assert!(output.status.success(), "status failed: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let list_vaults = || {
        let output = daemon_cmd()
            .args([
                "brain",
                "list",
                "--json",
                "--db",
                &db_path.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "brain list failed: {output:?}");
        output.stdout
    };
    let index_and_assert_instance = |repo_name: &str, expected_instance: &str| {
        let indexed_repo = dir.path().join(repo_name);
        write_test_repo(&indexed_repo);
        daemon_cmd()
            .args([
                "index",
                "--repo",
                &indexed_repo.display().to_string(),
                "--db",
                &db_path.display().to_string(),
            ])
            .assert()
            .success();
        let output = daemon_cmd()
            .args([
                "list-repos",
                "--db",
                &db_path.display().to_string(),
                "--json",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let repos: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            repos.as_array().unwrap().iter().any(|repo| {
                repo.get("instance_id").and_then(|value| value.as_str()) == Some(expected_instance)
            }),
            "no indexed repo retained logical instance {expected_instance}: {repos}"
        );
    };

    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_a)
        .assert()
        .success();
    let pid_a = read_pid();
    assert!(status().contains(&format!("Config: {}", canonical_a.display())));

    daemon_cmd()
        .args([
            "brain",
            "add",
            &vault_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_a.display().to_string(),
        ])
        .assert()
        .success();
    let vaults_before_mismatch = list_vaults();

    // A direct start against a live daemon may succeed only when the explicit
    // path canonicalizes to the daemon's typed configured provenance. Neither
    // a relative spelling nor a symlink changes config identity.
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_a)
        .assert()
        .success();
    assert_eq!(read_pid(), pid_a);

    let original_a = std::fs::read_to_string(&config_a).unwrap();
    std::fs::write(&config_a, format!("{original_a}\n# valid live edit\n")).unwrap();
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_a)
        .assert()
        .success();
    assert_eq!(read_pid(), pid_a);
    std::fs::write(&config_a, original_a).unwrap();

    let config_a_alias = dir.path().join("a-alias.toml");
    std::os::unix::fs::symlink(&canonical_a, &config_a_alias).unwrap();
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_a_alias)
        .assert()
        .success();
    assert_eq!(read_pid(), pid_a);

    let mut relative_start = daemon_action_cmd(&db_path, "start");
    relative_start
        .current_dir(dir.path())
        .arg("--config")
        .arg("a.toml")
        .assert()
        .success();
    assert_eq!(read_pid(), pid_a);

    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_b)
        .assert()
        .failure()
        .stderr(
            contains(canonical_a.to_str().unwrap())
                .and(contains(canonical_b.to_str().unwrap()))
                .and(contains("restart --config")),
        );
    assert_eq!(read_pid(), pid_a);
    assert_eq!(unsafe { libc::kill(pid_a, 0) }, 0);

    // Exercise DaemonClient::connect's same-version early-success gate, not
    // only the direct daemon-start path.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_b.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(says("restart --config"));
    assert_eq!(read_pid(), pid_a);
    assert_eq!(unsafe { libc::kill(pid_a, 0) }, 0);
    assert_eq!(list_vaults(), vaults_before_mismatch);

    // Read commands must enforce the same identity contract. In particular,
    // brain search used to swallow HybridClient::connect's mismatch and return
    // a successful direct-disk result, silently discarding the explicit config.
    daemon_cmd()
        .args([
            "brain",
            "search",
            "test",
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_b.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(
            contains("refusing direct")
                .and(contains("fallback"))
                .and(contains("restart --config")),
        );
    assert_eq!(read_pid(), pid_a);
    assert_eq!(unsafe { libc::kill(pid_a, 0) }, 0);

    daemon_cmd()
        .args([
            "brain",
            "add",
            &vault_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_b.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(says("restart --config"));
    assert_eq!(read_pid(), pid_a);
    assert_eq!(unsafe { libc::kill(pid_a, 0) }, 0);
    assert_eq!(list_vaults(), vaults_before_mismatch);

    daemon_cmd()
        .args([
            "brain",
            "refresh",
            &vault_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_b.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(says("restart --config"));
    assert_eq!(read_pid(), pid_a);
    assert_eq!(unsafe { libc::kill(pid_a, 0) }, 0);
    assert_eq!(list_vaults(), vaults_before_mismatch);

    // An explicit, authorized direct bypass is not a daemon fallback and must
    // retain its legacy behavior even when the live daemon uses another config.
    no_daemon_cmd()
        .args([
            "--no-daemon",
            "brain",
            "search",
            "test",
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_b.display().to_string(),
        ])
        .assert()
        .success();

    let occupied_ui_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_ui_port_arg = occupied_ui_port.local_addr().unwrap().port().to_string();
    daemon_cmd()
        .args([
            "ui",
            "--no-open",
            "--port",
            &occupied_ui_port_arg,
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_b.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(
            contains("refusing direct")
                .and(contains("fallback"))
                .and(contains("restart --config")),
        );
    assert_eq!(read_pid(), pid_a);
    assert_eq!(unsafe { libc::kill(pid_a, 0) }, 0);

    daemon_action_cmd(&db_path, "restart").assert().success();
    let pid_preserved = read_pid();
    assert_ne!(
        pid_preserved, pid_a,
        "restart must replace the daemon process"
    );
    assert!(status().contains(&format!("Config: {}", canonical_a.display())));
    index_and_assert_instance("repo-after-a", "restart-a");

    let binding_path = nestweaver_daemon::effective_config_binding_path(&instance_id);
    std::fs::remove_file(&binding_path).unwrap();
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_a)
        .assert()
        .failure()
        .stderr(says("effective config is unknown"));
    assert_eq!(read_pid(), pid_preserved);
    assert_eq!(unsafe { libc::kill(pid_preserved, 0) }, 0);
    daemon_action_cmd(&db_path, "restart")
        .assert()
        .failure()
        .stderr(says("daemon has not been shut down"));
    assert_eq!(read_pid(), pid_preserved);
    assert_eq!(unsafe { libc::kill(pid_preserved, 0) }, 0);
    assert!(status().contains(&format!("Config: {}", canonical_a.display())));

    nestweaver_daemon::lifecycle::write_effective_config_binding(
        &instance_id,
        &nestweaver_daemon::lifecycle::EffectiveConfigBinding::new(
            pid_preserved as u32,
            nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                path: canonical_a.to_str().unwrap().to_string(),
            },
        ),
    )
    .unwrap();
    std::fs::write(&binding_path, "{not-json").unwrap();
    daemon_action_cmd(&db_path, "restart")
        .assert()
        .failure()
        .stderr(says("daemon has not been shut down"));
    assert_eq!(read_pid(), pid_preserved);
    assert_eq!(unsafe { libc::kill(pid_preserved, 0) }, 0);

    // An explicit config resolves configuration intent, but it cannot prove
    // lifecycle ownership. Corrupt provenance therefore fails before shutdown
    // even when the operator supplies a config: otherwise a supervisor-owned
    // daemon could be replaced by a detached process.
    daemon_action_cmd(&db_path, "restart")
        .arg("--config")
        .arg(&config_b)
        .assert()
        .failure()
        .stderr(says("ownership could not be verified"));
    assert_eq!(read_pid(), pid_preserved);
    assert_eq!(unsafe { libc::kill(pid_preserved, 0) }, 0);

    nestweaver_daemon::lifecycle::write_effective_config_binding(
        &instance_id,
        &nestweaver_daemon::lifecycle::EffectiveConfigBinding::new_with_lifecycle_owner(
            pid_preserved as u32,
            nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                path: canonical_a.to_str().unwrap().to_string(),
            },
            nestweaver_daemon::lifecycle::DaemonLifecycleOwner::NestweaverManaged,
        ),
    )
    .unwrap();
    daemon_action_cmd(&db_path, "restart")
        .arg("--config")
        .arg(&config_b)
        .assert()
        .success();
    let pid_overridden = read_pid();
    assert_ne!(pid_overridden, pid_preserved);
    assert!(status().contains(&format!("Config: {}", canonical_b.display())));
    index_and_assert_instance("repo-after-b", "restart-b");

    let missing = dir.path().join("missing.toml");
    daemon_action_cmd(&db_path, "restart")
        .arg("--config")
        .arg(&missing)
        .assert()
        .failure()
        .stderr(says("daemon has not been shut down"));
    assert_eq!(read_pid(), pid_overridden);
    assert_eq!(unsafe { libc::kill(pid_overridden, 0) }, 0);

    let malformed = dir.path().join("malformed.toml");
    std::fs::write(&malformed, "instance_id = [invalid").unwrap();
    daemon_action_cmd(&db_path, "restart")
        .arg("--config")
        .arg(&malformed)
        .assert()
        .failure()
        .stderr(says("daemon has not been shut down"));
    assert_eq!(read_pid(), pid_overridden);
    assert_eq!(unsafe { libc::kill(pid_overridden, 0) }, 0);

    // Automatic cold starts ignore the stale live sidecar but reuse the last
    // configured daemon that actually reached readiness.
    daemon_action_cmd(&db_path, "stop").assert().success();
    let config_b_contents = std::fs::read_to_string(&config_b).unwrap();
    std::fs::write(&config_b, "instance_id = [broken").unwrap();
    daemon_cmd()
        .args([
            "brain",
            "search",
            "test",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .failure()
        .stderr(
            contains("persisted daemon config")
                .and(contains("refuses to fall back"))
                .and(contains("daemon --db")),
        );
    assert!(
        !nestweaver_daemon::socket_path(&instance_id).exists(),
        "invalid persisted intent must fail before spawning a daemon"
    );
    std::fs::write(&config_b, config_b_contents).unwrap();
    daemon_cmd()
        .args([
            "brain",
            "search",
            "test",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();
    assert!(status().contains(&format!("Config: {}", canonical_b.display())));
    daemon_action_cmd(&db_path, "stop").assert().success();
    nestweaver_daemon::lifecycle::write_effective_config_binding(
        &instance_id,
        &nestweaver_daemon::lifecycle::EffectiveConfigBinding::new(
            999,
            nestweaver_daemon::lifecycle::EffectiveConfigBindingSource::Configured {
                path: canonical_b.to_str().unwrap().to_string(),
            },
        ),
    )
    .unwrap();
    daemon_action_cmd(&db_path, "restart").assert().success();
    assert!(status().contains(&format!("Config: {}", canonical_b.display())));
    let pid_persisted = read_pid();
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config_a)
        .assert()
        .failure()
        .stderr(contains(canonical_b.display().to_string()).and(contains("restart --config")));
    assert_eq!(read_pid(), pid_persisted);
    assert_eq!(unsafe { libc::kill(pid_persisted, 0) }, 0);

    // Merely observing an incumbent with manual configless `start` is a no-op;
    // it must not erase persisted configured intent.
    daemon_action_cmd(&db_path, "start").assert().success();
    assert_eq!(read_pid(), pid_persisted);
    let persisted = nestweaver_daemon::lifecycle::read_last_successful_config(&db_path).unwrap();
    assert_eq!(Path::new(&persisted.config_path), canonical_b);

    // Once cold, reset is still the escape hatch — but it is now an explicit
    // `--reset` rather than a bare `start`. A configless start reuses persisted
    // intent at the daemon boundary (see
    // `daemon_configless_start_reuses_persisted_config_intent_until_reset`),
    // because the desktop app issues exactly that command and was silently
    // resetting configured databases to compiled defaults. Making a bare start
    // reuse intent is the fix; it forces reset to become something a user asks
    // for. Intent is still cleared only after the new default daemon is
    // healthy and attested.
    daemon_action_cmd(&db_path, "stop").assert().success();
    daemon_action_cmd(&db_path, "start")
        .arg("--reset")
        .assert()
        .success();
    assert!(status().contains("Config: none"));
    assert!(matches!(
        nestweaver_daemon::lifecycle::read_last_successful_config(&db_path),
        Err(nestweaver_daemon::lifecycle::LastSuccessfulConfigError::Absent { .. })
    ));

    daemon_action_cmd(&db_path, "stop").assert().success();
    daemon_action_cmd(&db_path, "restart")
        .arg("--config")
        .arg(&config_a)
        .assert()
        .success();
    assert!(status().contains(&format!("Config: {}", canonical_a.display())));
}

/// Restart's shared invariant on the failure side: when the start half cannot
/// proceed after the stop (here the persisted-intent record was corrupted
/// while the incumbent ran compiled defaults, so the configless replacement
/// start fails closed on the unreadable record), the command must attempt to
/// restore the previous configuration, must say the database currently has no
/// daemon when that restore cannot proceed either, and must name a remedy that
/// works from the state the user is actually in.
#[cfg(target_os = "linux")]
#[test]
fn daemon_restart_reports_daemonless_state_and_attempts_restore_when_start_half_fails() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("restart-restore").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);

    // A compiled-defaults incumbent whose persisted-intent record is then
    // corrupted: the bare replacement start fails closed on the record, and
    // the restore attempt fails pre-spawn on the same record. Directory and
    // file get the safe modes (0700/0600) so the failure is the corrupt
    // contents, not the permission checks.
    daemon_action_cmd(&db_path, "start").assert().success();
    let record_path = nestweaver_daemon::lifecycle::last_successful_config_path(&db_path);
    if let Some(parent) = record_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(&record_path, "{not-json").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&record_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // The fancy error renderer wraps lines, so assert short fragments that do
    // not span a wrap point. The remedy must name a command that succeeds
    // from this state — bare `daemon start` fails closed on the corrupt
    // record, so the headline names `start --config <path>` / `start --reset`.
    daemon_action_cmd(&db_path, "restart")
        .assert()
        .failure()
        .stderr(
            contains("previous daemon also failed")
                .and(contains("no daemon"))
                .and(contains("daemon --db"))
                .and(contains("start --reset")),
        );

    // Execute the printed remedy: `--reset` discards the corrupt record
    // before spawning, so it succeeds from exactly this state.
    daemon_action_cmd(&db_path, "start")
        .arg("--reset")
        .assert()
        .success();
}

#[test]
fn daemon_concurrent_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("concurrent").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start daemon.
    start_daemon(&db_path);

    // Launch two MCP brain_status queries simultaneously.
    let db1 = db_path.clone();
    let db2 = db_path.clone();

    let handle1 =
        std::thread::spawn(move || mcp_tool_call(&db1, "brain_status", serde_json::json!({})));
    let handle2 =
        std::thread::spawn(move || mcp_tool_call(&db2, "brain_status", serde_json::json!({})));

    let result1 = handle1.join().expect("thread 1 should not panic");
    let result2 = handle2.join().expect("thread 2 should not panic");

    // Both should contain a valid response with id=2.
    for (i, result) in [(1, &result1), (2, &result2)] {
        let tool_response = result
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|v| v.get("id") == Some(&serde_json::json!(2)))
            .unwrap_or_else(|| {
                panic!("query {i} should have a tools/call response; got: {result}")
            });

        assert!(
            tool_response.get("result").is_some(),
            "query {i} response should have a result field; got: {tool_response}"
        );
    }
}

#[test]
fn daemon_mcp_brain_add_source() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("addsrc").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    write_test_vault(&vault_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start daemon.
    start_daemon(&db_path);

    // Use brain_add_source MCP tool to add the vault.
    let add_output = mcp_tool_call(
        &db_path,
        "brain_add_source",
        serde_json::json!({
            "path": vault_dir.display().to_string()
        }),
    );

    // Find the tools/call response.
    let add_response = add_output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v.get("id") == Some(&serde_json::json!(2)))
        .unwrap_or_else(|| panic!("brain_add_source should return a response; got: {add_output}"));

    // Should not be an error.
    assert!(
        add_response.get("result").is_some(),
        "brain_add_source should succeed; got: {add_response}"
    );

    // Verify notes are indexed by querying brain_status.
    let status_output = mcp_tool_call(&db_path, "brain_status", serde_json::json!({}));
    let status_response = status_output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v.get("id") == Some(&serde_json::json!(2)))
        .expect("brain_status should return a response");

    let result_str = serde_json::to_string(&status_response["result"]).unwrap();

    // The vault notes should appear in the status output.
    assert!(
        result_str.contains("note") || result_str.contains("vault") || result_str.contains("Note"),
        "brain_status should show indexed notes after brain_add_source; got: {result_str}"
    );
}

#[test]
fn daemon_materialize_twice_no_broken_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&repo_dir);
    write_test_vault(&vault_dir);

    // Index repo to create the DB (no-daemon path).
    create_db(&repo_dir, &db_path);

    // Write a minimal instance config with a project.
    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
url = "file://{repo}"
name = "repo"

[[projects]]
name = "test-project"
description = "A test project"
repos = ["repo"]
"#,
            storage = dir.path().join("storage").display(),
            workspace = dir.path().join("workspace").display(),
            repo = repo_dir.display(),
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("storage")).unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // First materialize — should succeed and start the daemon.
    daemon_cmd()
        .args([
            "materialize-projects",
            "--config",
            &config_path.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Brief pause to let the file mtime settle (filesystem resolution).
    std::thread::sleep(Duration::from_millis(200));

    // Second materialize — previously triggered h2 broken-pipe because
    // the daemon's db_opened_at was stale after the first write.
    daemon_cmd()
        .args([
            "materialize-projects",
            "--config",
            &config_path.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();
}

#[test]
fn daemon_concurrent_client_during_write() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&repo_dir);
    write_test_vault(&vault_dir);
    create_db(&repo_dir, &db_path);

    let config_path = dir.path().join("instance.toml");
    let repo_url = format!("file://{}", repo_dir.display());
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
url = "{repo_url}"
name = "repo"

[[projects]]
name = "test-project"
description = "A test project"
repos = ["repo"]
"#,
            storage = dir.path().join("storage").display(),
            workspace = dir.path().join("workspace").display(),
            repo_url = repo_url,
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("storage")).unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // Start materialize in background thread.
    let db_str = db_path.display().to_string();
    let config_str = config_path.display().to_string();
    let materialize_handle = std::thread::spawn(move || {
        daemon_cmd()
            .args([
                "materialize-projects",
                "--config",
                &config_str,
                "--db",
                &db_str,
            ])
            .assert()
            .success();
    });

    // Brief pause to let materialize start.
    std::thread::sleep(Duration::from_millis(500));

    // Concurrent read — should NOT trigger a daemon restart.
    daemon_cmd()
        .args(["list-repos", "--db", &db_path.display().to_string()])
        .assert()
        .success();

    materialize_handle
        .join()
        .expect("materialize thread panicked");
}

#[test]
fn daemon_shutdown_rpc_exits_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start the daemon.
    start_daemon(&db_path);

    // Verify daemon is running.
    daemon_action_cmd(&db_path, "status").assert().success();

    // Stop via the CLI (which uses the Shutdown RPC).
    daemon_action_cmd(&db_path, "stop").assert().success();

    std::thread::sleep(Duration::from_secs(2));

    // Verify daemon is no longer running.
    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("not running"));
}

/// nw-019 root cause: the daemon adopted its db-path HASH as the instance_id
/// and stamped it on every repo/symbol it indexed, ignoring the logical
/// `instance_id` from the loaded `instance.toml`. Projects used the config
/// name while repos used the hash, so `--instance <config-name>` never matched
/// indexed code.
///
/// This test starts a daemon WITH `--config` (logical `instance_id =
/// "test-instance"`), indexes a repo through it, then lists the repos and
/// asserts every row carries the config's logical name — NOT an 8-hex hash.
#[test]
fn daemon_indexed_repo_carries_config_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&repo_dir);

    // Minimal instance config with a logical instance_id. Starting the daemon
    // with `--config` is what gives it a `data_instance_id` distinct from the
    // db-path hash.
    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
url = "file://{repo}"
name = "repo"
"#,
            storage = dir.path().join("storage").display(),
            workspace = dir.path().join("workspace").display(),
            repo = repo_dir.display(),
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("storage")).unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // Index through the daemon WITH --config. Autostart spawns the daemon with
    // `--config`, so the Index RPC stamps the config's logical instance_id.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_path.display().to_string(),
        ])
        .assert()
        .success();

    // List repos as JSON and inspect the stamped instance_id on every row.
    let output = daemon_cmd()
        .args([
            "list-repos",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .expect("list-repos failed to run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let repos: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("list-repos --json did not emit valid JSON");
    let arr = repos.as_array().expect("expected a JSON array of repos");
    assert!(
        !arr.is_empty(),
        "expected at least one indexed repo, got none: {stdout}"
    );

    for repo in arr {
        let iid = repo["instance_id"]
            .as_str()
            .expect("repo row missing instance_id");
        // The bug: repos stamped with the 8-hex db-path hash.
        let looks_like_hash = iid.len() == 8 && iid.chars().all(|c| c.is_ascii_hexdigit());
        assert!(
            !looks_like_hash,
            "repo instance_id looks like a db-path hash ({iid}); \
             expected the config's logical name 'test-instance'"
        );
        assert_eq!(
            iid, "test-instance",
            "indexed repo should carry the config's logical instance_id"
        );
    }
}

/// nw-019 T4: an explicit `nestweaver index --instance <name>` must override the
/// daemon's default instance (the config's logical `instance_id`) when threaded
/// through the RPC. Before T4 the `IndexRepoRequest` had no instance field, so
/// the flag was a silent no-op through the daemon and rows kept the config name.
///
/// This starts a daemon WITH `--config` (logical `instance_id = "test-instance"`),
/// indexes a repo through it WITH `--instance override-name`, then asserts every
/// repo row carries `override-name` — the explicit flag beats the config default.
#[test]
fn daemon_index_instance_flag_overrides_config() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&repo_dir);

    let config_path = dir.path().join("instance.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
instance_id = "test-instance"

[snapshot_storage]
backend = "local"
path = "{storage}"

[workspace]
backend = "local"
path = "{workspace}"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

[[repos]]
url = "file://{repo}"
name = "repo"
"#,
            storage = dir.path().join("storage").display(),
            workspace = dir.path().join("workspace").display(),
            repo = repo_dir.display(),
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("storage")).unwrap();
    std::fs::create_dir_all(dir.path().join("workspace")).unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // Index through the daemon WITH --config (default instance "test-instance")
    // but ALSO pass an explicit --instance override-name. The flag must win.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--config",
            &config_path.display().to_string(),
            "--instance",
            "override-name",
        ])
        .assert()
        .success();

    // List repos as JSON and inspect the stamped instance_id on every row.
    let output = daemon_cmd()
        .args([
            "list-repos",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .expect("list-repos failed to run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let repos: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("list-repos --json did not emit valid JSON");
    let arr = repos.as_array().expect("expected a JSON array of repos");
    assert!(
        !arr.is_empty(),
        "expected at least one indexed repo, got none: {stdout}"
    );

    for repo in arr {
        let iid = repo["instance_id"]
            .as_str()
            .expect("repo row missing instance_id");
        assert_eq!(
            iid, "override-name",
            "explicit --instance should override the config's default instance_id \
             (got '{iid}' — flag was ignored through the daemon RPC)"
        );
    }
}

/// nw-023: prove the DEFAULT daemon index path now reaches the gated auto-setup
/// helper. Before this change, `maybe_run_auto_setup` was only wired into the
/// `NESTWEAVER_NO_DAEMON=1` direct path, so the daemon branch (what real
/// interactive users hit) never ran setup OR printed the hint. Here we index
/// through the daemon from a controlled cwd and assert the gate behaved the same
/// as the direct-path regression test: piped stderr is not a TTY, so setup is
/// SKIPPED (no config-file pollution, no marker written) and the hint is printed.
#[test]
fn daemon_index_reaches_auto_setup_gate() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let cwd = dir.path().join("cwd");
    let db_path = dir.path().join("setup").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    // Deterministic detection surface without relying on host PATH (mirrors the
    // direct-path regression test in cli_test.rs).
    std::fs::create_dir_all(cwd.join(".cursor")).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);

    // Start daemon.
    start_daemon(&db_path);

    // Index through the daemon (NO NESTWEAVER_NO_DAEMON) from the controlled cwd.
    // The client process — which runs the gate — evaluates against this cwd.
    let output = daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .current_dir(&cwd)
        .output()
        .expect("daemon index failed to run");
    assert!(
        output.status.success(),
        "daemon index should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Skipped (non-TTY): the gate must not write setup files into the cwd...
    for f in [
        ".mcp.json",
        "AGENTS.md",
        ".claude",
        ".codex",
        ".github",
        ".cursor/mcp.json",
        ".devin/mcp_config.json",
    ] {
        assert!(
            !cwd.join(f).exists(),
            "daemon index must not write {f} into an unrelated cwd"
        );
    }
    // ...nor into the repo root...
    assert!(
        !repo_dir.join(".mcp.json").exists(),
        "non-TTY daemon index must not write into the repo either"
    );
    // ...nor write the marker (skip ≠ done, so a future interactive index still runs setup).
    let marker = db_path.with_file_name(format!(
        "{}.setup_done",
        db_path.file_name().unwrap().to_str().unwrap()
    ));
    assert!(
        !marker.exists(),
        "marker must only be written when setup actually ran, not on a skip"
    );
    // The hint proves the daemon branch reached the gate (previously it never did).
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nestweaver setup"),
        "daemon index must reach the gate and print the setup hint, got: {stderr}"
    );
}

/// nw-052 (P2a): the daemon's `index_repo` RPC must reject a colon (or
/// whitespace) `instance_id` at the RPC BOUNDARY — before it's stamped into a
/// `repo:<instance>:<hash>` uid. The CLI guards its own `--instance` flag and
/// would short-circuit a `nestweaver index --instance a:b` before the daemon
/// ever sees it, so a CLI-driven test can't isolate the server-side guard.
/// Here we drive the low-level gRPC client directly over the daemon's UDS
/// (admin), bypassing the CLI validation entirely — the rejection therefore
/// proves the RPC-boundary guard protects any client (e.g. a future MCP/other
/// caller), not just the CLI. Pre-fix this call SUCCEEDS and stamps `a:b`.
#[test]
fn daemon_index_rpc_rejects_colon_in_instance() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let status = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .expect("connect to daemon over UDS");
        let req = nestweaver_proto::IndexRepoRequest {
            repo_path: repo_dir.display().to_string(),
            instance_id: "a:b".to_string(),
            ..Default::default()
        };
        // The guard rejects before the stream opens, so the initial call errors.
        // Defensively drain any stream that does open, looking for an in-band
        // error status, so this test fails loudly if the guard ever regresses.
        match client.inner_mut().index_repo(req).await {
            Ok(resp) => {
                let mut stream = resp.into_inner();
                loop {
                    match stream.message().await {
                        Ok(Some(_)) => continue,
                        Ok(None) => break None,
                        Err(s) => break Some(s),
                    }
                }
            }
            Err(s) => Some(s),
        }
    });

    let status = status.expect("daemon must REJECT a colon instance_id, not accept it");
    assert_eq!(
        status.code(),
        tonic::Code::InvalidArgument,
        "expected invalid_argument, got: {status:?}"
    );
    assert!(
        status.message().contains("colon") || status.message().contains(':'),
        "error should explain the colon problem, got: {}",
        status.message()
    );
}

#[test]
fn daemon_merge_removes_source_sidecars_and_invalidates_rank() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("merge").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db_for_instance(&repo_dir, &db_path, "old");

    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let source_uid = store.list_repos(Some("old")).unwrap()[0].uid.clone();
    let generation_before = store.graph_generation();
    drop(store);
    seed_deletion_sidecars(&db_path, &source_uid);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let response = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .expect("connect to daemon over UDS");
        client.merge_instance("old", "new").await.unwrap()
    });
    assert_eq!(response.repos_reparented, 1);

    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(
        !load_filemeta_sidecar(&sidecar_path(&db_path, ".filemeta.json"))
            .repos
            .contains_key(&source_uid)
    );
    assert!(store.graph_generation() > generation_before);
    assert!(!sidecar_path(&db_path, ".pagerank.json").exists());
}

#[test]
fn daemon_merge_migrates_authored_extensions_for_every_reminted_code_uid() {
    use nestweaver_schema::uid::{file_uid, project_uid, repo_uid, symbol_uid};

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("extension-merge").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db_for_instance(&repo_dir, &db_path, "old");

    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let source_repo = store.list_repos(Some("old")).unwrap().remove(0);
    let source_file = store
        .list_files_by_repo(&source_repo.uid)
        .unwrap()
        .remove(0);
    let source_symbol = store
        .lookup_symbols_by_repo(&source_repo.uid)
        .unwrap()
        .remove(0);
    let source_project_uid = project_uid("old", "Extension migration");
    store
        .insert_project(&nestweaver_schema::Project {
            uid: source_project_uid.clone(),
            name: "Extension migration".to_string(),
            summary: None,
            instance_id: "old".to_string(),
        })
        .unwrap();

    let target_repo_uid = repo_uid("new", &source_repo.url);
    store
        .insert_repo(&nestweaver_schema::Repo {
            uid: target_repo_uid.clone(),
            instance_id: "new".to_string(),
            indexed_sha: "target-sha".to_string(),
            name: Some("target collision".to_string()),
            ..source_repo.clone()
        })
        .unwrap();
    let target_file_uid = file_uid(&target_repo_uid, &source_file.1);
    let target_symbol_uid = symbol_uid(
        &target_repo_uid,
        &source_symbol.file_path,
        &source_symbol.name,
        source_symbol.start_line,
    );
    let target_project_uid = project_uid("new", "Extension migration");
    let unrelated_uid = "note:vlt:unrelated:aaaaaaaaaaaa";

    let mut extensions = nestweaver_engine::ExtensionStore::new();
    nestweaver_engine::set_property(
        &mut extensions,
        &source_repo.uid,
        "owner",
        serde_json::json!("source-owner"),
    );
    nestweaver_engine::set_property(
        &mut extensions,
        &source_repo.uid,
        "source-only",
        serde_json::json!({"nested": [1, {"preserved": true}]}),
    );
    nestweaver_engine::set_property(
        &mut extensions,
        &source_file.0,
        "kind",
        serde_json::json!("file"),
    );
    nestweaver_engine::set_property(
        &mut extensions,
        &source_symbol.uid,
        "kind",
        serde_json::json!("symbol"),
    );
    nestweaver_engine::set_property(
        &mut extensions,
        &source_project_uid,
        "kind",
        serde_json::json!("project"),
    );
    nestweaver_engine::set_property(
        &mut extensions,
        &target_repo_uid,
        "owner",
        serde_json::json!("destination-owner"),
    );
    nestweaver_engine::set_property(
        &mut extensions,
        unrelated_uid,
        "keep",
        serde_json::json!(true),
    );
    nestweaver_engine::save_extensions(&db_path, &extensions).unwrap();
    let generation_before = store.graph_generation();
    drop(store);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let response = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        client.merge_instance("old", "new").await.unwrap()
    });
    assert_eq!(response.repos_reparented, 1);
    assert_eq!(response.projects_reparented, 1);
    stop_daemon(&db_path);

    let reopened = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(reopened.graph_generation() > generation_before);
    drop(reopened);
    let migrated = nestweaver_engine::load_extensions(&db_path);
    for source_uid in [
        source_repo.uid.as_str(),
        source_file.0.as_str(),
        source_symbol.uid.as_str(),
        source_project_uid.as_str(),
    ] {
        assert!(
            !migrated.contains_key(source_uid),
            "old key survived: {source_uid}"
        );
    }
    assert_eq!(
        nestweaver_engine::get_property(&migrated, &target_repo_uid, "owner"),
        Some(&serde_json::json!("destination-owner"))
    );
    assert_eq!(
        nestweaver_engine::get_property(&migrated, &target_repo_uid, "source-only"),
        Some(&serde_json::json!({"nested": [1, {"preserved": true}]}))
    );
    assert_eq!(
        nestweaver_engine::get_property(&migrated, unrelated_uid, "keep"),
        Some(&serde_json::json!(true))
    );
    assert!(!sidecar_path(&db_path, ".extensions.migration.json").exists());

    // Reopen through a fresh daemon and exercise the actual query_extensions
    // RPC, proving the migrated target UIDs are visible across process restart.
    start_daemon(&db_path);
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        for (uid, key, expected) in [
            (
                &target_repo_uid,
                "owner",
                serde_json::json!("destination-owner"),
            ),
            (&target_file_uid, "kind", serde_json::json!("file")),
            (&target_symbol_uid, "kind", serde_json::json!("symbol")),
            (&target_project_uid, "kind", serde_json::json!("project")),
        ] {
            let response = client
                .inner_mut()
                .query_extensions(nestweaver_proto::JsonRequest {
                    args_json: serde_json::json!({"uid": uid}).to_string(),
                })
                .await
                .unwrap()
                .into_inner();
            let result: serde_json::Value = serde_json::from_str(&response.result_json).unwrap();
            assert_eq!(result["uid"], uid.as_str());
            assert_eq!(result["properties"][key], expected);
        }
    });
    stop_daemon(&db_path);
}

#[test]
fn restored_pending_extension_migration_recovers_automatically_on_daemon_start() {
    use nestweaver_schema::uid::project_uid;

    let dir = tempfile::tempdir().unwrap();
    let source_data = dir.path().join("source-data");
    let source_db = source_data.join("test.lbug");
    std::fs::create_dir_all(&source_data).unwrap();
    let store = nestweaver_store::GraphStore::open_or_create(&source_db).unwrap();
    let source_uid = project_uid("old", "Restored migration");
    let destination_uid = project_uid("new", "Restored migration");
    store
        .insert_project(&nestweaver_schema::Project {
            uid: source_uid.clone(),
            name: "Restored migration".to_string(),
            summary: None,
            instance_id: "old".to_string(),
        })
        .unwrap();
    let mut extensions = nestweaver_engine::ExtensionStore::new();
    nestweaver_engine::set_property(
        &mut extensions,
        &source_uid,
        "nested",
        serde_json::json!({"backup": [true, {"path-independent": true}]}),
    );
    nestweaver_engine::save_extensions(&source_db, &extensions).unwrap();
    let mappings = store.plan_instance_uid_remaps("old", "new").unwrap();
    nestweaver_engine::prepare_instance_extension_migration(&source_db, "old", "new", &mappings)
        .unwrap();
    drop(store);

    let snapshot = dir.path().join("pending.nwsnap.zst");
    nestweaver_engine::backup_save(&nestweaver_engine::BackupConfig {
        db_path: source_db,
        output_path: snapshot.clone(),
        include_clones: false,
        instance_id: "backup-source".to_string(),
        workspace_path: None,
        overwrite: false,
    })
    .unwrap();
    let restored_data = dir.path().join("restored-data");
    nestweaver_engine::backup_restore(&nestweaver_engine::RestoreConfig {
        snapshot_path: snapshot,
        data_dir: restored_data.clone(),
        replace: true,
    })
    .unwrap();
    let restored_db = restored_data.join("test.lbug");
    assert!(sidecar_path(&restored_db, ".extensions.migration.json").exists());

    let _guard = DaemonGuard::new(&restored_db);
    start_daemon(&restored_db);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&restored_db)
            .await
            .unwrap();
        let response = client
            .inner_mut()
            .query_extensions(nestweaver_proto::JsonRequest {
                args_json: serde_json::json!({"uid": destination_uid}).to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        let result: serde_json::Value = serde_json::from_str(&response.result_json).unwrap();
        assert_eq!(
            result["properties"]["nested"],
            serde_json::json!({"backup": [true, {"path-independent": true}]})
        );
    });
    stop_daemon(&restored_db);

    let reopened = nestweaver_store::GraphStore::open(&restored_db).unwrap();
    assert!(!reopened.project_exists(&source_uid).unwrap());
    assert!(reopened.project_exists(&destination_uid).unwrap());
    drop(reopened);
    let migrated = nestweaver_engine::load_extensions(&restored_db);
    assert!(!migrated.contains_key(&source_uid));
    assert!(migrated.contains_key(&destination_uid));
    assert!(!sidecar_path(&restored_db, ".extensions.migration.json").exists());
}

#[test]
fn daemon_start_recovers_graph_applied_code_finalizers_before_real_readd() {
    use nestweaver_engine::resolution_cache::ResolutionDeps;

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("code-crash-recovery").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db_for_instance(&repo_dir, &db_path, "old");

    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let source_repo = store.list_repos(Some("old")).unwrap().remove(0);
    assert!(
        !store
            .lookup_symbols_by_repo(&source_repo.uid)
            .unwrap()
            .is_empty()
    );
    let filemeta_path = sidecar_path(&db_path, ".filemeta.json");
    let mut filemeta = load_filemeta_sidecar(&filemeta_path);
    filemeta.repos.entry(source_repo.uid.clone()).or_default();
    save_filemeta_sidecar(&filemeta, &filemeta_path).unwrap();
    let deps_path = sidecar_path(&db_path, ".resolution_deps.bin");
    let mut deps = ResolutionDeps::default();
    deps.set_deps_for_repo(
        &source_repo.uid,
        "main.js",
        std::collections::HashSet::from(["dep.js".to_string()]),
    );
    deps.save(&deps_path).unwrap();

    let mappings = store.plan_instance_uid_remaps("old", "new").unwrap();
    let prepared = nestweaver_engine::prepare_instance_extension_migration_with_finalizers(
        &db_path,
        "old",
        "new",
        &mappings,
        &nestweaver_engine::InstanceMigrationFinalizerPlan {
            repo_uids: vec![source_repo.uid.clone()],
            search_reconciliation_required: false,
        },
    )
    .unwrap();
    store.merge_instance_ids("old", "new").unwrap();
    nestweaver_engine::mark_instance_extension_migration_graph_applied(&db_path, &prepared)
        .unwrap();
    assert!(
        store
            .lookup_symbols_by_repo(&source_repo.uid)
            .unwrap()
            .is_empty()
    );
    drop(store);
    assert!(
        load_filemeta_sidecar(&filemeta_path)
            .repos
            .contains_key(&source_repo.uid)
    );
    assert!(!ResolutionDeps::load(&deps_path).is_empty_for_repo(&source_repo.uid));

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    assert!(
        !load_filemeta_sidecar(&filemeta_path)
            .repos
            .contains_key(&source_repo.uid)
    );
    assert!(ResolutionDeps::load(&deps_path).is_empty_for_repo(&source_repo.uid));
    assert!(!sidecar_path(&db_path, ".extensions.migration.json").exists());

    // Re-add the original source scope without --force. A stale `.filemeta`
    // slice would classify main.js as unchanged and restore no symbols.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "old",
        ])
        .assert()
        .success();
    stop_daemon(&db_path);

    let reopened = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(reopened.lookup_repo(&source_repo.uid).unwrap().is_some());
    assert!(
        !reopened
            .lookup_symbols_by_repo(&source_repo.uid)
            .unwrap()
            .is_empty(),
        "normal re-add treated the source repo file as unchanged"
    );
}

#[test]
fn daemon_start_recovers_graph_applied_vault_tantivy_scope() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("vault-crash-recovery").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    write_test_vault(&vault_dir);
    // nw-246: seed the repo under "old" as well.
    //
    // This test migrates an instance from "old" to "new", so its fixture needs
    // the database to BE "old". It previously indexed the repo config-lessly
    // (recording "default") and then added the vault under "old" — a
    // two-instance database, which is precisely the fork nw-246 now refuses to
    // create. The subject here is migration, not instance policy, so the fix is
    // to make the fixture internally consistent rather than to route around the
    // guard.
    create_db_for_instance(&repo_dir, &db_path, "old");

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--instance", "old", "--db"])
        .arg(&db_path)
        .assert()
        .success();
    stop_daemon(&db_path);

    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let source_vault = store.list_vaults(Some("old")).unwrap().remove(0);
    let source_note = store.list_notes(Some(&source_vault.uid)).unwrap().remove(0);
    let prepared = nestweaver_engine::prepare_instance_extension_migration_with_finalizers(
        &db_path,
        "old",
        "new",
        &[],
        &nestweaver_engine::InstanceMigrationFinalizerPlan {
            repo_uids: Vec::new(),
            search_reconciliation_required: true,
        },
    )
    .unwrap();
    store.merge_instance_ids("old", "new").unwrap();
    let destination_vault = store.list_vaults(Some("new")).unwrap().remove(0);
    nestweaver_engine::mark_instance_extension_migration_graph_applied(&db_path, &prepared)
        .unwrap();
    drop(store);

    let tantivy_path = nestweaver_mcp::tantivy_sidecar_path(&db_path);
    let stale = nestweaver_store::TantivyIndex::open_reader_only(&tantivy_path).unwrap();
    let stale_hits = stale.search("Hello", 10).unwrap();
    assert!(
        stale_hits
            .iter()
            .any(|hit| { hit.uid == source_note.uid && hit.vault_uid == source_vault.uid })
    );
    assert!(
        !stale_hits
            .iter()
            .any(|hit| { hit.uid == source_note.uid && hit.vault_uid == destination_vault.uid })
    );
    drop(stale);

    start_daemon(&db_path);
    stop_daemon(&db_path);

    let recovered = nestweaver_store::TantivyIndex::open_reader_only(&tantivy_path).unwrap();
    let recovered_hits = recovered.search("Hello", 10).unwrap();
    assert!(
        !recovered_hits
            .iter()
            .any(|hit| { hit.uid == source_note.uid && hit.vault_uid == source_vault.uid })
    );
    assert!(
        recovered_hits
            .iter()
            .any(|hit| { hit.uid == source_note.uid && hit.vault_uid == destination_vault.uid })
    );
    assert!(!sidecar_path(&db_path, ".extensions.migration.json").exists());
}

#[test]
fn daemon_project_casefold_collision_uses_exact_graph_winner_for_extension_union() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("project-collision").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    let winner_uid = "proj:new:000000000001";
    let target_loser_uid = "proj:new:ffffffffffff";
    let source_first_uid = "proj:old:111111111111";
    let source_second_uid = "proj:old:222222222222";
    // Reverse the natural winner/precedence order to prove DB insertion order
    // does not select the graph survivor or extension conflict winner.
    for project in [
        nestweaver_schema::Project {
            uid: source_second_uid.to_string(),
            name: "RoadMap".to_string(),
            summary: Some("source second".to_string()),
            instance_id: "old".to_string(),
        },
        nestweaver_schema::Project {
            uid: source_first_uid.to_string(),
            name: "roadmap".to_string(),
            summary: Some("source first".to_string()),
            instance_id: "old".to_string(),
        },
        nestweaver_schema::Project {
            uid: target_loser_uid.to_string(),
            name: "ROADMAP".to_string(),
            summary: Some("target loser".to_string()),
            instance_id: "new".to_string(),
        },
        nestweaver_schema::Project {
            uid: winner_uid.to_string(),
            name: "Roadmap".to_string(),
            summary: Some("target winner".to_string()),
            instance_id: "new".to_string(),
        },
    ] {
        store.insert_project(&project).unwrap();
    }
    let mut extensions = nestweaver_engine::ExtensionStore::new();
    for (uid, key, value) in [
        (winner_uid, "priority", serde_json::json!("winner")),
        (
            target_loser_uid,
            "priority",
            serde_json::json!("target-loser"),
        ),
        (
            target_loser_uid,
            "target-only",
            serde_json::json!({"legacy": true}),
        ),
        (
            source_first_uid,
            "priority",
            serde_json::json!("source-first"),
        ),
        (
            source_first_uid,
            "source-only",
            serde_json::json!({"source": 1}),
        ),
        (
            source_second_uid,
            "source-only",
            serde_json::json!({"source": 2}),
        ),
    ] {
        nestweaver_engine::set_property(&mut extensions, uid, key, value);
    }
    nestweaver_engine::save_extensions(&db_path, &extensions).unwrap();
    drop(store);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let response = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        client.merge_instance("old", "new").await.unwrap()
    });
    assert_eq!(response.projects_reparented, 2);
    stop_daemon(&db_path);

    let reopened = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let projects = reopened.list_projects().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].uid, winner_uid);
    assert_eq!(projects[0].name, "Roadmap");
    assert_eq!(projects[0].summary.as_deref(), Some("target winner"));
    drop(reopened);
    let migrated = nestweaver_engine::load_extensions(&db_path);
    for loser in [target_loser_uid, source_first_uid, source_second_uid] {
        assert!(!migrated.contains_key(loser), "loser survived: {loser}");
    }
    assert_eq!(
        nestweaver_engine::get_property(&migrated, winner_uid, "priority"),
        Some(&serde_json::json!("winner"))
    );
    assert_eq!(
        nestweaver_engine::get_property(&migrated, winner_uid, "target-only"),
        Some(&serde_json::json!({"legacy": true}))
    );
    assert_eq!(
        nestweaver_engine::get_property(&migrated, winner_uid, "source-only"),
        Some(&serde_json::json!({"source": 1}))
    );

    start_daemon(&db_path);
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        let response = client
            .inner_mut()
            .query_extensions(nestweaver_proto::JsonRequest {
                args_json: serde_json::json!({"uid": winner_uid}).to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        let result: serde_json::Value = serde_json::from_str(&response.result_json).unwrap();
        assert_eq!(result["properties"]["priority"], "winner");
        assert_eq!(result["properties"]["target-only"]["legacy"], true);
        assert_eq!(result["properties"]["source-only"]["source"], 1);
    });
    stop_daemon(&db_path);
}

#[test]
fn daemon_merge_rejects_self_merge_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("self-merge").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    let vault = nestweaver_schema::Vault {
        uid: "vlt:self:one".to_string(),
        name: "authored".to_string(),
        root_path: "/authored".to_string(),
        instance_id: "same".to_string(),
    };
    store.insert_vault(&vault).unwrap();
    store
        .insert_note(&nestweaver_schema::Note {
            uid: "note:self:one".to_string(),
            vault_uid: vault.uid.clone(),
            file_path: "authored.md".to_string(),
            title: "Authored".to_string(),
            note_kind: nestweaver_schema::NoteKind::General,
            word_count: 42,
            content_hash: "authored-hash".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        })
        .unwrap();
    store
        .insert_vault_note_edge(&vault.uid, "note:self:one")
        .unwrap();
    let generation_before = store.graph_generation();
    drop(store);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let error = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .expect("connect to daemon over UDS");
        client.merge_instance("same", "same").await.unwrap_err()
    });
    let status = error
        .downcast_ref::<tonic::Status>()
        .expect("merge RPC error should preserve tonic status");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert_eq!(store.graph_generation(), generation_before);
    assert_eq!(store.list_vaults(Some("same")).unwrap().len(), 1);
    assert_eq!(store.list_notes(Some(&vault.uid)).unwrap().len(), 1);
}

#[test]
fn daemon_purge_removes_repo_sidecars_and_invalidates_rank() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("purge").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db_for_instance(&repo_dir, &db_path, "old");

    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let source_uid = store.list_repos(Some("old")).unwrap()[0].uid.clone();
    let generation_before = store.graph_generation();
    drop(store);
    seed_deletion_sidecars(&db_path, &source_uid);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let saw_done = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .expect("connect to daemon over UDS");
        let mut stream = client.purge_instance("old").await.unwrap();
        let mut saw_done = false;
        while let Some(progress) = stream.message().await.unwrap() {
            saw_done |= progress.phase == nestweaver_proto::Phase::Done as i32;
        }
        saw_done
    });
    assert!(saw_done);

    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(
        !load_filemeta_sidecar(&sidecar_path(&db_path, ".filemeta.json"))
            .repos
            .contains_key(&source_uid)
    );
    assert!(store.graph_generation() > generation_before);
    assert!(!sidecar_path(&db_path, ".pagerank.json").exists());
}

#[test]
fn daemon_purge_orphan_only_code_finalizes_sidecars_and_rank() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("orphan-purge").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db_for_instance(&repo_dir, &db_path, "old");

    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    let source_uid = store.list_repos(Some("old")).unwrap()[0].uid.clone();
    // Simulate a partial prior mutation: only the registry row disappeared,
    // leaving code children and their repo_uid properties behind.
    store.delete_repo_node(&source_uid).unwrap();
    let generation_before = store.graph_generation();
    drop(store);
    seed_deletion_sidecars(&db_path, &source_uid);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let saw_done = rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        let mut stream = client.purge_instance("old").await.unwrap();
        let mut saw_done = false;
        while let Some(progress) = stream.message().await.unwrap() {
            saw_done |= progress.phase == nestweaver_proto::Phase::Done as i32;
        }
        saw_done
    });
    assert!(saw_done);

    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(store.graph_generation() > generation_before);
    assert!(
        !load_filemeta_sidecar(&sidecar_path(&db_path, ".filemeta.json"))
            .repos
            .contains_key(&source_uid)
    );
    assert!(!sidecar_path(&db_path, ".pagerank.json").exists());
}

#[test]
fn daemon_non_code_merge_and_purge_bump_generation_and_invalidate_rank() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("non-code-instance").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    store
        .insert_vault(&nestweaver_schema::Vault {
            uid: "vlt:old:docs".to_string(),
            name: "docs".to_string(),
            root_path: "/nonexistent/docs".to_string(),
            instance_id: "old".to_string(),
        })
        .unwrap();
    store
        .insert_project(&nestweaver_schema::Project {
            uid: "proj:old:work".to_string(),
            name: "work".to_string(),
            summary: None,
            instance_id: "old".to_string(),
        })
        .unwrap();
    let before_merge = store.graph_generation();
    drop(store);
    std::fs::write(
        sidecar_path(&db_path, ".pagerank.json"),
        r#"{"rank-sentinel":0.75}"#,
    )
    .unwrap();

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        let response = client.merge_instance("old", "new").await.unwrap();
        assert_eq!(response.vaults_reparented, 1);
        assert_eq!(response.projects_reparented, 1);
    });
    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(store.graph_generation() > before_merge);
    let before_purge = store.graph_generation();
    drop(store);
    assert!(!sidecar_path(&db_path, ".pagerank.json").exists());

    std::fs::write(
        sidecar_path(&db_path, ".pagerank.json"),
        r#"{"rank-sentinel":0.75}"#,
    )
    .unwrap();

    start_daemon(&db_path);
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        let mut stream = client.purge_instance("new").await.unwrap();
        while stream.message().await.unwrap().is_some() {}
    });
    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert!(store.graph_generation() > before_purge);
    assert!(!sidecar_path(&db_path, ".pagerank.json").exists());
}

#[test]
fn daemon_noop_merge_purge_and_prune_do_not_bump_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("noop-instance").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = nestweaver_store::GraphStore::open_or_create(&db_path).unwrap();
    let generation_before = store.graph_generation();
    drop(store);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        client.merge_instance("missing", "new").await.unwrap();
        let mut stream = client.purge_instance("missing").await.unwrap();
        while stream.message().await.unwrap().is_some() {}
        let pruned = client.prune_stale().await.unwrap();
        assert!(pruned.removed_repos.is_empty());
        assert!(pruned.removed_vaults.is_empty());
    });
    stop_daemon(&db_path);
    let store = nestweaver_store::GraphStore::open(&db_path).unwrap();
    assert_eq!(store.graph_generation(), generation_before);
}

/// Index a repo through the daemon under an explicit instance id so the repo
/// uid is identical across the initial index and any re-index (the tiered
/// change-detection sidecar is keyed by repo uid).
fn index_via_daemon_instance(repo_dir: &Path, db_path: &Path, instance: &str) {
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            instance,
        ])
        .assert()
        .success();
}

/// nw-048: `remove-repo` must drop the removed repo's change-detection sidecar
/// slices, so a later re-index of the SAME path re-indexes its files instead of
/// silently skipping every one as `Unchanged`. Pre-fix, the stale `.filemeta`
/// slice survived removal → the re-index found 0 files → the symbol was never
/// restored → search returned nothing. Driven end-to-end through the real
/// daemon (the sole DB writer in normal operation). A fixed `--instance` keeps
/// the repo uid stable across index/remove/re-index so the stale slice is
/// actually consulted (an instance mismatch would mint a new uid and mask it).
#[test]
fn daemon_remove_repo_then_reindex_restores_symbols() {
    const INSTANCE: &str = "nw048";
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("rr").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Repo with a distinctive symbol name we can search for.
    std::fs::create_dir_all(&repo_dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    std::fs::write(repo_dir.join("m.js"), "function cleanfn() { return 1; }").unwrap();
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(&repo_dir)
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
        .current_dir(&repo_dir)
        .output()
        .unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // Initial index through the daemon (auto-starts it) creates the DB + the
    // `.filemeta` sidecar slice under a fixed instance/uid.
    index_via_daemon_instance(&repo_dir, &db_path, INSTANCE);
    std::thread::sleep(Duration::from_secs(3));

    // Sanity: the symbol is searchable before removal. Route the search through
    // the daemon (its live store) — a NESTWEAVER_NO_DAEMON read-only open could
    // observe a stale snapshot while the daemon holds the write lock.
    daemon_cmd()
        .args(["search", "cleanfn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("cleanfn"));

    // Remove the repo through the daemon (normal operation). This deletes the
    // repo's graph nodes/symbols; the fix additionally drops its `.filemeta`
    // and `.resolution_deps` sidecar slices.
    daemon_cmd()
        .args([
            "remove-repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("symbol(s) deleted"));

    // Re-index the SAME path through the daemon under the SAME instance/uid.
    // We assert on the daemon's OWN report of how many files it re-indexed,
    // which is deterministic and needs no read-back (a post-removal read of the
    // store can return stale rows from the daemon's in-memory query cache, and a
    // NESTWEAVER_NO_DAEMON read taken before the forked daemon fully releases the
    // lock observes a stale pre-removal snapshot — both would mask the bug).
    //
    // Pre-fix: the orphaned `.filemeta` slice makes m.js classify as `Unchanged`
    // → the daemon re-indexes 0 files → the deleted symbol is never restored
    // ("Indexed 0 files"). Post-fix: the slice was dropped on removal → the
    // daemon re-indexes the file ("Indexed 1 files") and restores the symbol.
    let reindex = daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            INSTANCE,
        ])
        .assert()
        .success();
    let reindex_out = reindex.get_output();
    let reindex_log = format!(
        "{}{}",
        String::from_utf8_lossy(&reindex_out.stdout),
        String::from_utf8_lossy(&reindex_out.stderr),
    );
    assert!(
        reindex_log.contains("Indexed 1 files"),
        "re-index after remove-repo must re-index the file (nw-048); \
         pre-fix it reports 'Indexed 0 files'. Got:\n{reindex_log}"
    );
}

/// nw-054: a query routed through the daemon AFTER a `remove-repo` mutation must
/// reflect the deletion — it must NOT return the removed symbol out of a stale
/// in-memory cache. This is the read-back the nw-048 test deliberately AVOIDED
/// (it asserted on re-index file count instead, because a post-removal read gave
/// a false GREEN by returning the deleted symbol).
///
/// Root cause: `remove_repo` deleted the graph rows but never bumped
/// `graph_generation`. The daemon's `symbol_name_cache` (backing `search`) is
/// keyed on that generation and had been populated by the pre-removal search, so
/// the second search hit the cache and returned the deleted symbol. The fix
/// bumps `graph_generation` on remove (mirroring `index`), invalidating the
/// generation-keyed caches. Driven end-to-end through the real daemon — the sole
/// DB writer and the live query store — with a fixed `--instance` so the repo
/// uid is stable.
#[test]
fn daemon_remove_repo_invalidates_query_cache() {
    const INSTANCE: &str = "nw054";
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("rr54").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Repo with a distinctive symbol name we can search for.
    std::fs::create_dir_all(&repo_dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    std::fs::write(repo_dir.join("m.js"), "function gonefn() { return 1; }").unwrap();
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(&repo_dir)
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
        .current_dir(&repo_dir)
        .output()
        .unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // Initial index through the daemon (auto-starts it) under a fixed instance.
    index_via_daemon_instance(&repo_dir, &db_path, INSTANCE);
    std::thread::sleep(Duration::from_secs(3));

    // Prime the daemon's in-memory `symbol_name_cache` with a search that finds
    // the symbol (populates the cache at the current graph_generation).
    daemon_cmd()
        .args(["search", "gonefn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("Found").and(contains("gonefn")));

    // Remove the repo through the daemon (normal operation).
    daemon_cmd()
        .args([
            "remove-repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success()
        .stdout(contains("symbol(s) deleted"));

    // The read-back nw-048 avoided: a search through the SAME daemon must now
    // report the symbol as gone. Pre-fix the stale generation-keyed cache still
    // returns "Found 1 symbol(s)"; post-fix the generation bump invalidates it
    // and the daemon re-scans the store → "No symbols found".
    daemon_cmd()
        .args(["search", "gonefn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("No symbols found"));
}

/// nw-054 (sibling coverage): `prune-stale` deletes graph nodes for repos whose
/// working tree has vanished, but — like `remove-repo` before the fix — it did
/// not bump `graph_generation`. So a `search` primed before the prune kept
/// returning the pruned symbol out of the stale generation-keyed
/// `symbol_name_cache`. The fix bumps the generation after a prune removes
/// anything (mirroring `remove_repo`/`index`), invalidating those caches.
///
/// This is the same read-back nw-054 proved for `remove-repo`, driven through
/// the real daemon (the sole DB writer and live query store): index a repo,
/// prime the symbol cache with a search, delete the repo's working tree so it is
/// now stale, prune it via the daemon, then re-search and assert the symbol is
/// gone. Pre-fix the stale cache returns "Found"; post-fix the bump forces a
/// re-scan → "No symbols found".
///
/// `remove-vault` and `remove-project` take the identical one-line
/// `bump_and_persist_generation()` fix after their deletions (they delete note
/// and project nodes respectively); this prune-stale case exercises the shared
/// generation-invalidation pathway end-to-end for all three.
#[test]
fn daemon_prune_stale_invalidates_query_cache() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("ps54").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Repo with a distinctive symbol name we can search for.
    std::fs::create_dir_all(&repo_dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    std::fs::write(repo_dir.join("m.js"), "function prunedfn() { return 1; }").unwrap();
    StdCommand::new("git")
        .args(["add", "."])
        .current_dir(&repo_dir)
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
        .current_dir(&repo_dir)
        .output()
        .unwrap();

    let _guard = DaemonGuard::new(&db_path);

    // Initial index through the daemon (auto-starts it).
    index_via_daemon(&repo_dir, &db_path);
    std::thread::sleep(Duration::from_secs(3));

    // Prime the daemon's in-memory `symbol_name_cache` with a search that finds
    // the symbol (populates the cache at the current graph_generation).
    daemon_cmd()
        .args(["search", "prunedfn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("Found").and(contains("prunedfn")));

    // Make the repo stale: its working tree no longer exists on disk. The DB
    // (under db_path) is untouched — only the source tree is removed.
    std::fs::remove_dir_all(&repo_dir).unwrap();

    // Prune through the same running daemon — detects the vanished tree and
    // deletes the repo's files + symbols.
    daemon_cmd()
        .args(["prune-stale", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("Pruned").and(contains("stale source")));

    // Read-back through the SAME daemon: the pruned symbol must be gone. Pre-fix
    // the stale generation-keyed cache still returns "Found 1 symbol(s)";
    // post-fix the generation bump invalidates it and the daemon re-scans the
    // store → "No symbols found".
    daemon_cmd()
        .args(["search", "prunedfn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("No symbols found"));
}

/// nw-055 (P1a): `prune-stale` must drop the pruned repo's change-detection
/// sidecar slices — the exact data-loss class nw-048 fixed for `remove-repo`,
/// but in the prune path. Pre-fix, `prune-stale` deleted the graph rows but left
/// the repo's `.filemeta` slice behind. So if the working tree returns at the
/// SAME path, the stale slice classifies its files as `Unchanged` (same size →
/// Tier-2 skip) → a re-index finds 0 files → the symbol is never restored →
/// search returns nothing. The fix drops the sidecar slices inside
/// `prune_stale_repos` (uid-scoped, fail-safe), mirroring `remove_repo`.
///
/// Driven end-to-end through the real daemon (the sole DB writer). A fixed
/// `--instance` keeps the repo uid stable across index/prune/re-index so the
/// stale slice is actually consulted. We assert on the daemon's OWN re-index
/// file count (deterministic, no read-back needed) exactly as nw-048 does.
#[test]
fn daemon_prune_stale_drops_sidecar_slices_so_readd_reindexes() {
    const INSTANCE: &str = "nw055";
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("ps55").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Helper: init a git repo at repo_dir with the distinctive symbol file.
    let make_repo = || {
        std::fs::create_dir_all(&repo_dir).unwrap();
        StdCommand::new("git")
            .args(["init"])
            .current_dir(&repo_dir)
            .output()
            .unwrap();
        std::fs::write(repo_dir.join("m.js"), "function readdfn() { return 1; }").unwrap();
        StdCommand::new("git")
            .args(["add", "."])
            .current_dir(&repo_dir)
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
            .current_dir(&repo_dir)
            .output()
            .unwrap();
    };

    make_repo();

    let _guard = DaemonGuard::new(&db_path);

    // Initial index through the daemon under a fixed instance/uid creates the DB
    // + the `.filemeta` sidecar slice.
    index_via_daemon_instance(&repo_dir, &db_path, INSTANCE);
    std::thread::sleep(Duration::from_secs(3));

    // Sanity: the symbol is searchable before the prune.
    daemon_cmd()
        .args(["search", "readdfn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("readdfn"));

    // Make the repo stale: remove its working tree so prune-stale detects it.
    std::fs::remove_dir_all(&repo_dir).unwrap();

    // Prune through the daemon. Pre-fix this leaks the `.filemeta` slice.
    daemon_cmd()
        .args(["prune-stale", "--db", &db_path.display().to_string()])
        .assert()
        .success();

    // The working tree returns at the SAME path with the SAME file (same size).
    make_repo();

    // Re-index the SAME path through the daemon under the SAME instance/uid.
    // Pre-fix: the orphaned `.filemeta` slice makes m.js classify `Unchanged`
    // → the daemon re-indexes 0 files → the symbol is never restored ("Indexed
    // 0 files"). Post-fix: prune dropped the slice → the daemon re-indexes the
    // file ("Indexed 1 files") and restores the symbol.
    let reindex = daemon_cmd()
        .args([
            "index",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            INSTANCE,
        ])
        .assert()
        .success();
    let reindex_out = reindex.get_output();
    let reindex_log = format!(
        "{}{}",
        String::from_utf8_lossy(&reindex_out.stdout),
        String::from_utf8_lossy(&reindex_out.stderr),
    );
    assert!(
        reindex_log.contains("Indexed 1 files"),
        "re-index after prune-stale must re-index the file (nw-055/P1a); \
         pre-fix it reports 'Indexed 0 files'. Got:\n{reindex_log}"
    );

    // And the symbol is searchable again through the daemon (nw-054 fixed the
    // query cache, so this read-back is now reliable too).
    daemon_cmd()
        .args(["search", "readdfn", "--db", &db_path.display().to_string()])
        .assert()
        .success()
        .stdout(contains("readdfn"));
}

/// Run `search <query> --json` against the DB directly and return the `uid` of
/// the first hit. Used to obtain a real, indexed symbol UID for impact tests.
fn first_search_uid(db_path: &Path, query: &str) -> String {
    let output = no_daemon_cmd()
        .args([
            "search",
            query,
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .expect("search failed to run");
    assert!(
        output.status.success(),
        "search must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("search --json must emit valid JSON");
    // `search --json` carries its own truncation contract: {results, returned,
    // limit, truncated}. Accept the pre-6.4 bare array too, so this helper is
    // not a second place that has to be updated in lockstep with the shape.
    let rows = payload
        .get("results")
        .filter(|results| results.is_array())
        .unwrap_or(&payload);
    rows.as_array()
        .or_else(|| rows.get("results").and_then(serde_json::Value::as_array))
        .and_then(|arr| arr.first())
        .and_then(|row| row["uid"].as_str())
        .unwrap_or_else(|| panic!("search for '{query}' must return at least one uid: {payload}"))
        .to_string()
}

/// Parse the `tools/call` response (id=2) out of an MCP stdio transcript and
/// return its `structuredContent`, asserting the call did not error.
fn mcp_structured_content(output: &str) -> serde_json::Value {
    let response = output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value.get("id") == Some(&serde_json::json!(2)))
        .unwrap_or_else(|| panic!("tools/call response missing from: {output}"));
    assert_eq!(
        response["result"]["isError"],
        serde_json::json!(false),
        "tool call must succeed: {response}"
    );
    response["result"]["structuredContent"].clone()
}

/// List repos through the daemon and return the parsed JSON array.
fn list_repos_json_via_daemon(db_path: &Path) -> Vec<serde_json::Value> {
    let output = daemon_cmd()
        .args([
            "list-repos",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .expect("list-repos failed to run");
    assert!(
        output.status.success(),
        "list-repos must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<Vec<serde_json::Value>>(stdout.trim())
        .expect("list-repos --json did not emit a valid JSON array")
}

/// nw-089: the daemon-proxy `brain_remove_source` MCP write tool must RESOLVE a
/// path/name target to the repo uid and actually delete it — pre-fix the proxy
/// sent the raw target string as `repo_uid`, matched nothing, and silently
/// reported success. Driven over stdio MCP in daemon mode against a running
/// daemon, mirroring `daemon_mcp_brain_add_source`.
#[test]
fn daemon_mcp_brain_remove_source() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("remsrc").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // Sanity: the repo is indexed before removal.
    let before = list_repos_json_via_daemon(&db_path);
    assert_eq!(
        before.len(),
        1,
        "fixture should start with exactly one indexed repo: {before:?}"
    );

    // Remove it via the daemon-proxy MCP tool, addressing the repo by PATH
    // (the shape that pre-fix silently no-opped).
    let remove_output = mcp_tool_call_in_mode(
        &db_path,
        "brain_remove_source",
        serde_json::json!({ "target": repo_dir.display().to_string() }),
        McpMode::Daemon,
    );
    let removed = mcp_structured_content(&remove_output);
    assert_eq!(
        removed["kind"],
        serde_json::json!("repo"),
        "brain_remove_source must report removing a repo: {removed}"
    );

    // The repo must actually be gone when read back through the daemon.
    let after = list_repos_json_via_daemon(&db_path);
    assert!(
        after.is_empty(),
        "brain_remove_source must delete the repo, but list-repos still shows: {after:?}"
    );
}

/// `impact` must fail closed on unknown/garbage UIDs — exit 2, never a
/// false-green `[]` exit 0. DIRECT path (NESTWEAVER_NO_DAEMON=1).
#[test]
fn daemon_impact_fail_closed_direct() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("impact-direct").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let valid_uid = first_search_uid(&db_path, "greet");

    // Garbage UID → exit 2.
    no_daemon_cmd()
        .args([
            "impact",
            "sym:totally:bogus:uid:99999",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);

    // Well-formed but nonexistent UID → exit 2.
    no_daemon_cmd()
        .args([
            "impact",
            "sym:repo:default:deadbeef00:deadbeef00:deadbeef00:1",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);

    // A real indexed symbol's UID still resolves → exit 0.
    no_daemon_cmd()
        .args(["impact", &valid_uid, "--db", &db_path.display().to_string()])
        .assert()
        .code(0);
}

/// Same fail-closed contract through a RUNNING daemon (the
/// `try_hybrid_json_rpc` → `brain_impact` path, which must map the tool's
/// `status: not_found` onto exit 2).
#[test]
fn daemon_impact_fail_closed_via_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("impact-daemon").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    // Obtain a real UID before starting the daemon (direct read).
    let valid_uid = first_search_uid(&db_path, "greet");

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // Garbage UID → exit 2.
    daemon_cmd()
        .args([
            "impact",
            "sym:totally:bogus:uid:99999",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);

    // Well-formed but nonexistent UID → exit 2.
    daemon_cmd()
        .args([
            "impact",
            "sym:repo:default:deadbeef00:deadbeef00:deadbeef00:1",
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .code(2);

    // A real indexed symbol's UID still resolves → exit 0.
    daemon_cmd()
        .args(["impact", &valid_uid, "--db", &db_path.display().to_string()])
        .assert()
        .code(0);
}

/// Busy-port honesty: when another process holds the UI port, the daemon's
/// `serve_ui` returns `ok: false` and the CLI must map that (and any
/// `ok: false` generally) to a NON-ZERO exit instead of reporting success.
#[test]
fn daemon_ui_busy_port_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // Hold the port with a foreign listener so the daemon's bind probe fails.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    daemon_cmd()
        .args([
            "ui",
            "--db",
            &db_path.display().to_string(),
            "--port",
            &port.to_string(),
            "--no-open",
        ])
        .assert()
        .failure()
        .stderr(contains("already in use"));
}

/// Final-hunt regression: `daemon stop` must not declare success while a
/// daemon is still serving. When the pidfile has been lost (the old launchd
/// stop path removed it after booting out a dead job, leaving a detached
/// daemon alive), `stop` must find the serving process via the socket's
/// kernel-reported peer PID and stop THAT — and `status` must not report
/// "not running" while the socket still answers.
#[test]
fn daemon_stop_without_pidfile_stops_serving_daemon_via_socket() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let pidfile = nestweaver_daemon::pidfile_path(&instance_id);
    let socket = nestweaver_daemon::socket_path(&instance_id);
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Simulate the state the buggy launchd stop path left behind: pidfile
    // removed while the daemon still serves the socket.
    std::fs::remove_file(&pidfile).unwrap();

    // status must not lie about the still-serving daemon.
    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("running"));

    // stop must terminate the serving daemon and only then claim success.
    daemon_action_cmd(&db_path, "stop")
        .assert()
        .success()
        .stderr(contains("Daemon stopped."));

    // The process is really gone and the socket no longer answers.
    let ps_ok = StdCommand::new("ps")
        .args(["-p", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(!ps_ok, "daemon process {pid} must be gone after stop");
    assert!(
        std::os::unix::net::UnixStream::connect(&socket).is_err(),
        "socket must not answer after stop"
    );

    daemon_action_cmd(&db_path, "status")
        .assert()
        .success()
        .stdout(contains("not running"));
}

/// Extract the `tools/call` response (id == 2) from MCP stdio output.
fn mcp_call_response(output: &str) -> serde_json::Value {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v.get("id") == Some(&serde_json::json!(2)))
        .unwrap_or_else(|| panic!("expected a tools/call response; got: {output}"))
}

/// Final-hunt Z-2 (item 1): extension tool argument errors surfaced over
/// daemon stdio must use the standard `tool <name> failed:` format — stdio
/// MCP clients never speak gRPC, so a "gRPC error:" prefix misleads them.
#[test]
fn daemon_extension_arg_errors_use_tool_failed_format() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("test.lbug");
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // MCP-visible path: query_extensions.
    //
    // nw-410 CHANGED WHICH LAYER ANSWERS THESE, and the expectations move with
    // it. The either/or requirement is now declared in the schema as
    // `anyOf: [{required:["uid"]}, {required:["key","value"]}]` — which is what
    // lets `tools/list` and the generated guide state it, instead of
    // `brain_guide` rendering "Key parameters: —" for a tool that hard-errors
    // without arguments. So VALIDATION now rejects the call before dispatch, and
    // the handler's own message is shadowed on this route.
    //
    // NOTHING IS LOST IN PRECISION, which is why the two expectations below
    // DIFFER. The renderer reports only the members a branch is actually
    // MISSING, so it is instance-aware:
    //   {}                  -> "either 'uid' or both 'key' and 'value'"
    //   { "key": "owner" }  -> "either 'uid' or 'value'"
    // The second names exactly the one field the caller still owes — the same
    // information the handler's "'value' is required when 'key' is given"
    // carried, plus the alternative form. Asserting both cases against the SAME
    // string would have hidden that and let a future change collapse the
    // partial case back to a generic list without failing anything.
    //
    // The raw-gRPC handler (`server.rs`) is untouched and still produces the
    // pointed message for direct gRPC clients, so nothing is lost there.
    for (args, needle) in [
        (
            serde_json::json!({}),
            "invalid arguments for tool 'query_extensions': /: schema keyword 'anyOf' failed — provide either 'uid' or both 'key' and 'value'",
        ),
        (
            serde_json::json!({ "key": "owner" }),
            "invalid arguments for tool 'query_extensions': /: schema keyword 'anyOf' failed — provide either 'uid' or 'value'",
        ),
    ] {
        let output = mcp_tool_call_in_mode(&db_path, "query_extensions", args, McpMode::Daemon);
        let response = mcp_call_response(&output);
        assert_eq!(
            response["result"]["isError"],
            serde_json::json!(true),
            "expected a tool error; got: {response}"
        );
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(needle), "unexpected error text: {text}");
        assert!(
            !text.starts_with("gRPC error:"),
            "tool error must not be mislabeled as a transport error: {text}"
        );
    }

    // Raw-gRPC path: set_extension (the MCP schema's required fields mask
    // these, but direct gRPC clients still hit the daemon handler).
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut client = nestweaver_client::DaemonClient::connect_existing(&db_path)
            .await
            .unwrap();
        let status = client
            .inner_mut()
            .set_extension(nestweaver_proto::JsonRequest {
                args_json: serde_json::json!({ "uid": "note:x", "key": "owner" }).to_string(),
            })
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "tool set_extension failed: 'value' is required"
        );
    });
}

#[test]
fn brain_refresh_preflight_reads_local_registrations_without_status_warming() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let db = dir.path().join("refresh-registration.lbug");
    let vault = dir.path().join("vault");
    write_test_vault(&vault);
    let _guard = IsolatedDaemonGuard::new(&db, &home);
    let command = || {
        let mut cmd = daemon_cmd();
        isolate_nestweaver_cmd(&mut cmd, &home);
        cmd.timeout(Duration::from_secs(60));
        cmd
    };
    command()
        .args(["daemon", "--db"])
        .arg(&db)
        .args(["start", "--idle-timeout", "0"])
        .env("RUST_LOG", "nestweaver_daemon=debug,nestweaver_mcp=debug")
        .assert()
        .success();
    command()
        .args(["brain", "add"])
        .arg(&vault)
        .args(["--instance", "registered", "--name", "stored-vault", "--db"])
        .arg(&db)
        .assert()
        .success();

    // The write invalidates the startup status snapshots. A refresh with a
    // foreign explicit instance must still refuse, and an unspecified one
    // must adopt the registered identity without asking for full status.
    command()
        .args(["brain", "refresh"])
        .arg(&vault)
        .args(["--instance", "foreign", "--db"])
        .arg(&db)
        .assert()
        .failure()
        .stderr(contains("already registered under instance 'registered'"));
    command()
        .args(["brain", "refresh"])
        .arg(&vault)
        .args(["--db"])
        .arg(&db)
        .arg("--json")
        .assert()
        .success()
        .stdout(contains("stored-vault"));
    let list = command()
        .args(["brain", "list", "--json", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(list.status.success());
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["instance_id"], "registered");
    assert_eq!(rows[0]["name"], "stored-vault");

    let logs_dir = home
        .join("state/nestweaver")
        .join(nestweaver_daemon::instance_id_from_db_path(&db));
    let logs = || -> String {
        std::fs::read_dir(&logs_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("daemon.log.")
            })
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        wait_until(Duration::from_secs(5), || logs()
            .matches("vault registration inventory read")
            .count()
            >= 2),
        "{}",
        logs()
    );
    let trace = logs();
    assert_eq!(
        trace.matches("status snapshot requested").count(),
        0,
        "{trace}"
    );
    assert_eq!(
        trace.matches("status snapshot build started").count(),
        4,
        "only startup prewarm should build status: {trace}"
    );
}

/// Final-hunt Z-2 (item 2): a vault added via the CLI and via MCP
/// brain_add_source must land under the SAME instance id. Before the fix the
/// MCP daemon path sent an empty instance_id, which a config-less daemon
/// resolved to its db-path hash — duplicating the vault under two UIDs.
#[test]
fn daemon_mcp_and_cli_add_source_share_default_instance() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    write_test_vault(&vault_dir);

    // CLI add first (no daemon): stamps the vault under the CLI's resolved
    // default instance id "default".
    no_daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db"])
        .arg(&db_path)
        .assert()
        .success();

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // MCP brain_add_source over the daemon must resolve the same "default".
    let add_output = mcp_tool_call_in_mode(
        &db_path,
        "brain_add_source",
        serde_json::json!({ "path": vault_dir.display().to_string() }),
        McpMode::Daemon,
    );
    let add_response = mcp_call_response(&add_output);
    assert_eq!(
        add_response["result"]["isError"],
        serde_json::json!(false),
        "brain_add_source should succeed; got: {add_response}"
    );

    // Exactly one vault row, under the CLI's "default" instance.
    let status_deadline = std::time::Instant::now() + Duration::from_secs(25);
    let status = loop {
        let output = mcp_tool_call_in_mode(
            &db_path,
            "brain_status",
            serde_json::json!({}),
            McpMode::Daemon,
        );
        let status = mcp_call_response(&output);
        assert_eq!(status["result"]["isError"], false, "{status}");
        if status_observation::is_current(&status["result"]["structuredContent"]) {
            break status;
        }
        assert!(
            std::time::Instant::now() < status_deadline,
            "MCP status did not provide a current observation: {status}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let vaults = status["result"]["structuredContent"]["vaults"]
        .as_array()
        .unwrap_or_else(|| panic!("brain_status should list vaults; got: {status}"));
    assert_eq!(
        vaults.len(),
        1,
        "CLI add + MCP add of the same vault must be idempotent; got: {vaults:?}"
    );
    assert_eq!(vaults[0]["instance_id"], "default");
}

/// Only these two publication guards are transient readiness failures. Exact
/// messages prevent permission, lookup, and pinned-source errors being hidden.
fn note_metadata_readiness_retryable(response: &serde_json::Value) -> bool {
    if response.get("error").is_some() || response["result"]["isError"] != serde_json::json!(true) {
        return false;
    }
    let Some(content) = response["result"]["content"].as_array() else {
        return false;
    };
    if content.len() != 1 || content[0]["type"] != "text" {
        return false;
    }
    matches!(
        content[0]["text"].as_str(),
        Some(
            "tool note_get failed: note read overlaps index publication; retry after publication completes"
        ) | Some("tool note_get failed: note index changed while reading; restart pagination")
            | Some(
                "tool note_get failed: note changed while it was being read during an index run; retry"
            )
    )
}

#[test]
fn note_metadata_readiness_classifier_retries_only_publication_guards() {
    let error = |message: &str| {
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2,
            "result": { "isError": true, "content": [{ "type": "text", "text": message }] }
        })
    };
    for message in [
        "tool note_get failed: note read overlaps index publication; retry after publication completes",
        "tool note_get failed: note index changed while reading; restart pagination",
        "tool note_get failed: note changed while it was being read during an index run; retry",
    ] {
        assert!(
            note_metadata_readiness_retryable(&error(message)),
            "{message}"
        );
    }
    for message in [
        "tool note_get refused: permission denied",
        "tool note_get failed: no note found with title 'Hello'",
        "tool note_get failed: note body changed; restart at body_offset 0 without body_version",
        "tool note_get failed: note body changed or became unavailable; restart pagination",
        "tool note_get failed: native read admission exceeded its deadline",
        "tool note_get failed: unrelated error",
        "tool backlinks failed: note index changed while reading; restart pagination",
        "tool note_get failed: permission denied: note index changed while reading; restart pagination",
    ] {
        assert!(
            !note_metadata_readiness_retryable(&error(message)),
            "{message}"
        );
    }
    let mut successful =
        error("tool note_get failed: note index changed while reading; restart pagination");
    successful["result"]["isError"] = serde_json::json!(false);
    assert!(!note_metadata_readiness_retryable(&successful));
    let mut rpc_error =
        error("tool note_get failed: note index changed while reading; restart pagination");
    rpc_error["error"] = serde_json::json!({ "code": -32603, "message": "RPC failed" });
    assert!(!note_metadata_readiness_retryable(&rpc_error));
    assert!(!note_metadata_readiness_retryable(&serde_json::json!({})));
}

/// Final-hunt Z-2 (item 3a): note_get over the daemon must return the same
/// `frontmatter` and `outline` fields the local path returns.
#[test]
fn daemon_note_get_returns_frontmatter_and_outline() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(
        vault_dir.join("note1.md"),
        "---\nstatus: active\nowner: z2\n---\n# Hello\nBody text.\n## Details\nMore content.",
    )
    .unwrap();

    no_daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db"])
        .arg(&db_path)
        .assert()
        .success();

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // Socket readiness precedes background migration of a directly indexed
    // vault. Retry only the two explicit publication guards until it settles.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let response = loop {
        let output = mcp_tool_call_in_mode(
            &db_path,
            "note_get",
            serde_json::json!({ "title": "Hello", "include_body": false }),
            McpMode::Daemon,
        );
        let response = mcp_call_response(&output);
        if note_metadata_readiness_retryable(&response) {
            assert!(
                std::time::Instant::now() < deadline,
                "note metadata publication did not settle within 10s; response: {response}; raw stdout: {output}"
            );
            eprintln!("waiting for note metadata publication; response: {response}");
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }
        assert!(
            response.get("error").is_none()
                && response["result"]["isError"] == serde_json::json!(false)
                && response["result"]["structuredContent"].is_object(),
            "note metadata request failed; response: {response}; raw stdout: {output}"
        );
        break response;
    };
    let note = &response["result"]["structuredContent"];
    assert_eq!(
        note["frontmatter"],
        serde_json::json!({ "status": "active", "owner": "z2" }),
        "daemon note_get must round-trip frontmatter; got: {note}"
    );
    let outline = note["outline"]
        .as_array()
        .unwrap_or_else(|| panic!("daemon note_get must include an outline; got: {note}"));
    let texts: Vec<&str> = outline.iter().filter_map(|h| h["text"].as_str()).collect();
    assert_eq!(texts, ["Hello", "Details"], "outline headings; got: {note}");
}

/// A normal incremental vault refresh must stay behind the daemon's one-writer
/// boundary. Before RefreshVaultSince existed, registration discovery
/// autostarted the daemon and the command then tried to open a second writable
/// GraphStore, deterministically failing on the database lock.
#[test]
fn brain_refresh_since_uses_daemon_owned_writer_and_updates_search() {
    let dir = tempfile::tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let db_path = dir.path().join("test.lbug");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("note.md"), "# Alpha\n\nold text\n").unwrap();

    no_daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault_dir)
        .args(["--db"])
        .arg(&db_path)
        .assert()
        .success();

    let _guard = DaemonGuard::new(&db_path);
    std::fs::write(vault_dir.join("note.md"), "# Beta Sentinel\n\nnew text\n").unwrap();
    daemon_cmd()
        .args(["brain", "refresh"])
        .arg(&vault_dir)
        .args(["--db"])
        .arg(&db_path)
        .args(["--since", "1970-01-01T00:00:00Z"])
        .assert()
        .success()
        .stderr(contains("[Done] Incremental refresh"))
        .stderr(predicates::str::contains("Could not set lock").not());

    daemon_cmd()
        .args(["brain", "search", "Beta Sentinel", "--json", "--db"])
        .arg(&db_path)
        .assert()
        .success()
        .stdout(contains("Beta Sentinel"));
}

/// THE acceptance test for the runtime-leftovers sweep, end to end over real
/// child processes against SCRATCH roots (never the operator's):
///
///  1. `daemon gc` reclaims orphaned entries under all three roots —
///     persistent state, `$XDG_RUNTIME_DIR`, and the `/tmp` socket fallback
///     (exercised for real: the scratch runtime root is deep enough to push
///     the socket path past the 104-byte `sun_path` limit);
///  2. a RUNNING daemon's files are spared under every root — the gc child
///     is a separate process, so the kernel-attested database write lock
///     genuinely names the daemon — and its socket still answers afterwards;
///  3. a clean `daemon stop` of the temp-database daemon then leaves no
///     state or runtime directory behind.
#[test]
fn gc_spares_running_daemon_reaps_orphans_and_stop_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("brain.lbug");
    let state = tmp.path().join("state");
    // Deep enough that runtime/nestweaver/<id>/daemon.sock exceeds 104 bytes,
    // forcing the sun_path fallback branch for real.
    let runtime = tmp
        .path()
        .join("runtime-with-deliberately-deep-nesting")
        .join("of-directories-pushing-the-socket-path")
        .join("past-the-104-byte-sun-path-limit");
    let fallback = tmp.path().join("fallback");

    let scratch_cmd = |action: &str| {
        let mut cmd = daemon_cmd();
        cmd.env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", &fallback)
            .args(["daemon", "--db", &db_path.display().to_string(), action]);
        cmd
    };

    scratch_cmd("start").assert().success();
    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let runtime_sock = runtime
        .join("nestweaver")
        .join(&instance_id)
        .join("daemon.sock");
    assert!(
        runtime_sock.as_os_str().len() >= 104,
        "the test requires the fallback branch, but {} fits sun_path",
        runtime_sock.display()
    );
    let sock = fallback.join(&instance_id).join("daemon.sock");
    let readiness = wait_for_daemon_readiness(
        Duration::from_secs(30),
        Duration::from_millis(50),
        || std::os::unix::net::UnixStream::connect(&sock).map(drop),
        || {
            note_stop_failure(stop_daemon_checked_with(scratch_cmd("stop")));
        },
    );
    assert!(
        readiness.is_ok(),
        "daemon socket {} never came up: {readiness:?}",
        sock.display()
    );

    // Seed a non-temp database deletion under a reachable parent.
    let orphan_db_parent = tempfile::tempdir_in("/var/tmp").expect("non-temp scratch dir");
    let orphan_db = orphan_db_parent.path().join("brain.lbug");
    let orphan = "0011aabb";
    let orphan_state = state.join("nestweaver").join(orphan);
    std::fs::create_dir_all(&orphan_state).unwrap();
    std::fs::write(
        orphan_state.join("daemon.log"),
        format!(
            "[daemon] starting for {} (instance x-{orphan})\n",
            orphan_db.display()
        ),
    )
    .unwrap();
    let orphan_runtime = runtime.join("nestweaver").join(orphan);
    std::fs::create_dir_all(&orphan_runtime).unwrap();
    std::fs::write(orphan_runtime.join("daemon.spawnlock"), b"").unwrap();
    let orphan_fallback = fallback.join(orphan);
    std::fs::create_dir_all(&orphan_fallback).unwrap();

    // Global sweep (no --db): `--db` now scopes gc to one instance, so this
    // counterweight must omit it to still reap the unrelated orphan.
    let mut gc = daemon_cmd();
    gc.env_remove("TMPDIR")
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", &fallback)
        .args(["daemon", "gc"])
        .assert()
        .success()
        .stdout(contains("Removed 1 instance(s) (3 director(ies))"))
        .stdout(contains("spared (database write lock held): 1"))
        .stdout(contains("spared (pidfile lock held): 1"));

    // The orphan is reclaimed under all three roots.
    assert!(!orphan_state.exists(), "orphaned state dir must go");
    assert!(!orphan_runtime.exists(), "orphaned runtime dir must go");
    assert!(!orphan_fallback.exists(), "orphaned fallback dir must go");

    // The live daemon's files survive under every root...
    assert!(state.join("nestweaver").join(&instance_id).exists());
    assert!(runtime.join("nestweaver").join(&instance_id).exists());
    assert!(fallback.join(&instance_id).exists());
    // ...and its socket still answers.
    std::os::unix::net::UnixStream::connect(&sock)
        .expect("the live daemon's socket must still answer after gc");

    // A clean shutdown of the temp-database daemon leaves nothing behind.
    scratch_cmd("stop").assert().success();
    assert!(
        !state.join("nestweaver").join(&instance_id).exists(),
        "clean stop must unlink the state dir"
    );
    assert!(
        !runtime.join("nestweaver").join(&instance_id).exists(),
        "clean stop must unlink the runtime dir"
    );
    assert!(
        !fallback.join(&instance_id).exists(),
        "clean stop must unlink the socket-fallback dir"
    );
}

/// `daemon gc --db PATH` must only reap that database's instance dirs.
/// A live daemon for PATH is still spared; a different instance's orphan remains.
#[test]
fn daemon_gc_db_scopes_to_that_instance_and_spares_a_live_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("brain.lbug");
    let other_db = tmp.path().join("other.lbug");
    let state = tmp.path().join("state");
    let runtime = tmp.path().join("runtime");
    let fallback = tmp.path().join("fallback");

    let isolate = |cmd: &mut Command| {
        cmd.env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("NESTWEAVER_SOCK_FALLBACK_DIR", &fallback);
    };

    let mut start = daemon_cmd();
    isolate(&mut start);
    start
        .args(["daemon", "--db", &db_path.display().to_string(), "start"])
        .assert()
        .success();

    let instance_id = nestweaver_daemon::instance_id_from_db_path(&db_path);
    let other_id = nestweaver_daemon::instance_id_from_db_path(&other_db);
    assert_ne!(instance_id, other_id);

    let sock = runtime
        .join("nestweaver")
        .join(&instance_id)
        .join("daemon.sock");
    let readiness = wait_for_daemon_readiness(
        Duration::from_secs(30),
        Duration::from_millis(50),
        || std::os::unix::net::UnixStream::connect(&sock).map(drop),
        || {
            let mut stop = daemon_cmd();
            isolate(&mut stop);
            stop.args(["daemon", "--db", &db_path.display().to_string(), "stop"]);
            note_stop_failure(stop_daemon_checked_with(stop));
        },
    );
    assert!(readiness.is_ok(), "daemon never came up: {readiness:?}");

    let other_state = state.join("nestweaver").join(&other_id);
    std::fs::create_dir_all(&other_state).unwrap();
    std::fs::write(
        other_state.join("daemon.log"),
        format!(
            "[daemon] starting for {} (instance x-{other_id})\n",
            other_db.display()
        ),
    )
    .unwrap();
    let other_runtime = runtime.join("nestweaver").join(&other_id);
    std::fs::create_dir_all(&other_runtime).unwrap();
    std::fs::write(other_runtime.join("daemon.spawnlock"), b"").unwrap();

    let mut gc = daemon_cmd();
    isolate(&mut gc);
    gc.args(["daemon", "--db", &db_path.display().to_string(), "gc"])
        .assert()
        .success();

    assert!(
        other_state.exists(),
        "scoped gc --db must not delete another instance's dirs"
    );
    assert!(
        state.join("nestweaver").join(&instance_id).exists(),
        "live daemon for --db must be spared"
    );
    std::os::unix::net::UnixStream::connect(&sock)
        .expect("live daemon socket must still answer after scoped gc");

    let mut stop = daemon_cmd();
    isolate(&mut stop);
    stop.args(["daemon", "--db", &db_path.display().to_string(), "stop"])
        .assert()
        .success();
}

/// nw-246 (daemon path): a config-less `nestweaver index` through a RUNNING
/// DAEMON must adopt the instance the database records — not write `default`
/// and fork the graph.
///
/// This is the test whose absence let the defect ship. The original nw-246
/// repro ran with `NESTWEAVER_ALLOW_NO_DAEMON=1`, which exercises
/// `resolve_instance_id_for_db` — the one route that already had the guard.
/// The daemon branch in `src/main.rs` returns before ever reaching it, and the
/// daemon's own fallback never consulted the store, so the documented default
/// path was unguarded while the fix looked verified.
///
/// Deliberately uses `daemon_cmd()` (no `NESTWEAVER_NO_DAEMON`) with an
/// explicitly started daemon, and asserts the daemon is actually serving before
/// the assertion that matters — otherwise a silent fallback to the direct store
/// would make this pass for exactly the wrong reason.
#[test]
fn daemon_configless_index_adopts_the_recorded_instance_not_default() {
    let dir = tempfile::tempdir().unwrap();
    let first_repo = dir.path().join("first");
    let second_repo = dir.path().join("second");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&first_repo);
    write_test_repo(&second_repo);

    // Establish the database's recorded identity as something that is NOT
    // "default", so a fallback to the ambient default is visible.
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &first_repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "recorded-one",
        ])
        .assert()
        .success();

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // The daemon really is serving. Without this the test would still pass if
    // the CLI quietly fell back to the direct store, which is the guarded
    // route — i.e. it would pass for the reason that hid the bug.
    let status = daemon_cmd()
        .args(["daemon", "--db", &db_path.display().to_string(), "status"])
        .output()
        .unwrap();
    let status_text = String::from_utf8_lossy(&status.stdout).to_string();
    assert!(
        status.status.success() && status_text.contains("unning"),
        "the daemon must be serving for this test to exercise the daemon \
         route:\n{status_text}"
    );

    // Config-less, instance-less index of a SECOND repo through the daemon.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &second_repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    let output = daemon_cmd()
        .args([
            "list-repos",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let repos: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("list-repos --json: {e}\n{stdout}"));
    let arr = repos.as_array().expect("expected a JSON array of repos");

    // Counterweight: BOTH repos must be present. If the second index silently
    // no-opped, every row would trivially carry the recorded instance and the
    // assertion below would prove nothing.
    assert_eq!(
        arr.len(),
        2,
        "both repos must be indexed for this to test anything:\n{stdout}"
    );
    for repo in arr {
        assert_eq!(
            repo["instance_id"].as_str(),
            Some("recorded-one"),
            "a config-less index through the daemon must adopt the instance the \
             database RECORDS; writing `default` here is the nw-246 fork:\n{stdout}"
        );
    }
}

/// nw-246: the same guarantee for MCP `brain_add_source`, which is a separate
/// entry point sending its own `instance_id: String::new()`.
///
/// "The daemon computation is shared" is an argument, not a test — and the
/// argument is exactly what was believed about the CLI path.
#[test]
fn mcp_add_source_adopts_the_recorded_instance_not_default() {
    let dir = tempfile::tempdir().unwrap();
    let first_repo = dir.path().join("first");
    let second_repo = dir.path().join("second");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&first_repo);
    write_test_repo(&second_repo);

    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &first_repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "recorded-one",
        ])
        .assert()
        .success();

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let request = format!(
        concat!(
            r#"{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"t","version":"1"}}}}}}"#,
            "\n",
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"#,
            r#""name":"brain_add_source","arguments":{{"path":"{}"}}}}}}"#,
            "\n"
        ),
        second_repo.display()
    );
    let mcp = daemon_cmd()
        .args(["mcp", "--db", &db_path.display().to_string()])
        .write_stdin(request)
        .output()
        .unwrap();
    let mcp_out = String::from_utf8_lossy(&mcp.stdout).to_string();

    let output = daemon_cmd()
        .args([
            "list-repos",
            "--db",
            &db_path.display().to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let repos: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("list-repos --json: {e}\n{stdout}"));
    let arr = repos.as_array().expect("expected a JSON array of repos");

    assert_eq!(
        arr.len(),
        2,
        "brain_add_source must actually have added the second repo, or this \
         asserts nothing.\nmcp said:\n{mcp_out}\nrepos:\n{stdout}"
    );
    for repo in arr {
        assert_eq!(
            repo["instance_id"].as_str(),
            Some("recorded-one"),
            "MCP add-source must adopt the recorded instance too:\n{stdout}"
        );
    }
}

/// nw-246 (second hole): the ambiguity refusal must be reachable, and must be
/// reachable THROUGH THE DAEMON.
///
/// Two things were wrong. `resolve_instance_id_for_db` returned the recorded
/// value before ever consulting `observed_instance_ids`, so the refusal was
/// unreachable for any database that had a record — and since
/// `ensure_data_instance_id` runs on every index and never replaces, that is
/// every database written under 8.0.0. And the daemon had no refusal at all.
///
/// The sequence below is entirely supported behaviour: two STATED indexes,
/// which pass by design, leave a database holding two instances. A third,
/// config-less index then had no safe default — and silently picked one.
#[test]
fn daemon_refuses_a_configless_write_when_the_database_is_ambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let first_repo = dir.path().join("first");
    let second_repo = dir.path().join("second");
    let third_repo = dir.path().join("third");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&first_repo);
    write_test_repo(&second_repo);
    write_test_repo(&third_repo);

    for (repo, instance) in [(&first_repo, "one"), (&second_repo, "two")] {
        no_daemon_cmd()
            .args([
                "index",
                "--repo",
                &repo.display().to_string(),
                "--db",
                &db_path.display().to_string(),
                "--instance",
                instance,
            ])
            .assert()
            .success();
    }

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let refused = daemon_cmd()
        .args([
            "index",
            "--repo",
            &third_repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "a config-less index against a database holding two instances has no \
         safe default and must be refused, not resolved to one of them"
    );
    let stderr: String = String::from_utf8_lossy(&refused.stderr)
        .replace('\u{2502}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        stderr.contains("one") && stderr.contains("two"),
        "the refusal must NAME the instances it found, so the caller can pick \
         one or merge them:\n{stderr}"
    );

    // Counterweight: STATING an instance resolves the ambiguity. Without this
    // the refusal above would be indistinguishable from a daemon that has
    // simply stopped accepting indexes.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &third_repo.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "one",
        ])
        .assert()
        .success();
}

/// nw-275: the ambiguity guard must see the database as it is AT THE WRITE,
/// not as it was at boot.
///
/// It was computed once in `run_server` and stored as a plain `Vec<String>`,
/// read frozen by ten consumers. A database that became multi-instance DURING
/// the daemon's lifetime stayed unguarded for the rest of it — while the CLI
/// re-read on every invocation. The two routes nw-246 aligned would have
/// diverged again, on staleness rather than logic.
///
/// The sequence is ordinary: start a daemon against a single-instance
/// database (nothing ambiguous at boot), add a second instance through that
/// same daemon with an explicit `--instance` (allowed by design), then make an
/// unqualified write. Under the boot snapshot the third write sails through
/// against a database that is now genuinely ambiguous.
#[test]
fn ambiguity_arising_after_boot_is_still_refused() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    let third = dir.path().join("third");
    let db_path = dir.path().join("test.lbug");

    write_test_repo(&first);
    write_test_repo(&second);
    write_test_repo(&third);

    // Single instance at boot: nothing for the guard to complain about.
    no_daemon_cmd()
        .args([
            "index",
            "--repo",
            &first.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "one",
        ])
        .assert()
        .success();

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // The counterweight, and it has to come first: an unqualified write must
    // SUCCEED while the database is still unambiguous. Without this the test
    // would pass against a daemon that refuses everything.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &second.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    // Now make it ambiguous THROUGH THE RUNNING DAEMON — a stated instance,
    // which is a supported operation and precisely how this happens in life.
    daemon_cmd()
        .args([
            "index",
            "--repo",
            &third.display().to_string(),
            "--db",
            &db_path.display().to_string(),
            "--instance",
            "two",
        ])
        .assert()
        .success();

    // The same unqualified write that succeeded a moment ago must now be
    // refused. Under the boot snapshot it was not.
    let refused = daemon_cmd()
        .args([
            "index",
            "--repo",
            &second.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "the database became multi-instance while this daemon was running; an \
         unqualified write must be refused with the state as it IS, not as it \
         was at boot"
    );
    let stderr: String = String::from_utf8_lossy(&refused.stderr)
        .replace('\u{2502}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        stderr.contains("one") && stderr.contains("two"),
        "the refusal must name both instances it can now see:\n{stderr}"
    );

    // nw-277: the remedy must be one this route can actually carry.
    // `IndexRepoRequest` has no config field and a running daemon's
    // configuration is fixed at start, so telling the user to pass `--config`
    // sends them to re-run the command, send the same empty instance, and get
    // the same refusal — having done exactly what the error asked.
    assert!(
        stderr.contains("--instance"),
        "the refusal must offer `--instance`, which the request DOES carry:\n{stderr}"
    );
    assert!(
        !stderr.contains("or a `--config`"),
        "the refusal must not offer a bare `--config` as the fix; this request \
         cannot carry one:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// nw-299(b) — `clusters` text mode must honour `--limit` on BOTH routes.
// ---------------------------------------------------------------------------

/// Six mutually-disconnected call cycles, so clustering finds six communities
/// no matter how the partition is seeded.
fn write_six_community_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for g in 1..=6 {
        std::fs::write(
            dir.join(format!("g{g}.js")),
            format!(
                "export function g{g}a() {{ return g{g}b(); }}\n\
                 export function g{g}b() {{ return g{g}c(); }}\n\
                 export function g{g}c() {{ return g{g}a(); }}\n"
            ),
        )
        .unwrap();
    }
}

/// The daemon branch of `Commands::Clusters` never put `limit`/`members` into
/// the tool args and carried its own inline print loop with the bounding
/// removed, so every `--limit` produced byte-identical output — measured at
/// 7,967,385 bytes for four different combinations on the reporter's graph,
/// while the direct path bounded correctly.
#[test]
fn clusters_text_honours_limit_on_the_daemon_route() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_six_community_repo(&repo);
    let db = dir.path().join("clusters.lbug");

    no_daemon_cmd()
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();

    start_daemon(&db);
    let _guard = DaemonGuard::new(&db);

    let run = |limit: &str| -> String {
        let out = daemon_cmd()
            .args(["clusters", "--db"])
            .arg(&db)
            .args(["--limit", limit])
            .timeout(Duration::from_secs(60))
            .output()
            .unwrap();
        assert!(out.status.success(), "clusters --limit {limit} failed");
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let two = run("2");
    let five = run("5");

    assert_ne!(
        two, five,
        "two different --limit values produced byte-identical output, so the \
         flag reached nothing:\n{two}"
    );
    assert_eq!(
        two.matches("cohesion=").count(),
        2,
        "--limit 2 must print two communities:\n{two}"
    );
    assert_eq!(
        five.matches("cohesion=").count(),
        5,
        "--limit 5 must print five communities:\n{five}"
    );
    // The bound is only honest if it says what it dropped — the direct path
    // already does, and the point of sharing one renderer is that both do.
    assert!(
        two.contains("4 more community(ies) not shown"),
        "the truncation must be disclosed, not silent:\n{two}"
    );
    assert!(
        two.contains("Clusters (6,"),
        "and the PRE-cap total must survive the cap:\n{two}"
    );
}

/// Flatten a miette-rendered diagnostic so a phrase assertion cannot be broken
/// by line wrapping.
///
/// miette wraps to the terminal width and prefixes continuation lines with its
/// box-drawing gutter, so a two-word phrase can arrive as `Permission\n  │
/// denied`. That is exactly how this test failed on CI while passing on a
/// developer machine: the wrap point moved with the tempdir path length, so the
/// assertion was width-dependent rather than behaviour-dependent.
///
/// Only assertions against text that is rendered *inside* a diagnostic block
/// need this. A phrase from a plain `eprintln!` warning cannot wrap.
fn flatten_diagnostic(stderr: &str) -> String {
    stderr
        .replace(
            ['\u{2502}', '\u{256d}', '\u{2570}', '\u{2500}', '\u{00d7}'],
            " ",
        )
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// nw-309 (client half) — a daemon that will never boot must be reported at
// once, not at the boot ceiling.
// ---------------------------------------------------------------------------

/// `contains`, but against the FLATTENED diagnostic — so an assertion tests
/// what the message SAYS rather than how wide the terminal was.
///
/// nw-261. `flatten_diagnostic` reached this file and not its assertions: six
/// `.stderr(contains(...))` calls in
/// `daemon_restart_preserves_and_overrides_live_effective_config_without_early_shutdown`
/// still read the raw bytes, and every phrase they assert is rendered INSIDE a
/// miette diagnostic (the message is built in `nestweaver-client` and reaches
/// the user through `into_diagnostic`). Unlike the CI failure that fired, the
/// interpolated paths in that message come AFTER the asserted phrases, so the
/// wrap position is a function of the phrase text and the render width alone —
/// deterministic, and therefore latent rather than flaky. A width change flips
/// all six at once.
///
/// One predicate, so the next site is cheap. Deliberately NOT loosened to
/// single words: `contains("Permission")` passes on a message that lost
/// `denied`.
#[cfg(target_os = "linux")]
fn says(phrase: &'static str) -> impl predicates::Predicate<[u8]> {
    predicates::function::function(move |bytes: &[u8]| {
        flatten_diagnostic(&String::from_utf8_lossy(bytes)).contains(phrase)
    })
    .fn_name("flattened diagnostic contains")
}

/// The wrapped form this helper exists for, captured verbatim from the CI run
/// that failed on 2026-08-29 while the same test passed locally. Asserting on
/// the raw string here would fail, which is what makes this test non-vacuous:
/// it pins the actual defect rather than the fixed rendering.
#[test]
fn flatten_diagnostic_recovers_a_phrase_miette_wrapped() {
    let as_ci_rendered = "  \u{00d7} create log dir: /tmp/.tmph9AjEh/state/nestweaver/982eefe7: Permission\n  \u{2502} denied (os error 13). Check the daemon logs:";

    assert!(
        !as_ci_rendered.contains("Permission denied"),
        "fixture must reproduce the wrap, or this test proves nothing"
    );
    assert!(flatten_diagnostic(as_ci_rendered).contains("Permission denied"));
    assert!(flatten_diagnostic(as_ci_rendered).contains("create log dir"));
}

/// `spawn_daemon` used to drop the spawned `Child` with all three streams sent
/// to `/dev/null`, and the readiness loop's only early abort reads the PIDFILE.
/// A daemon that dies BEFORE writing a pidfile therefore leaves the loop
/// nothing to observe: "will never boot" and "still booting" are the same
/// observation, and the caller waits out the whole ceiling.
///
/// Staged with an unwritable state directory, so the daemon cannot create its
/// runtime directory and exits in milliseconds without ever writing a pidfile.
/// `XDG_STATE_HOME` is honoured on every platform precisely so a test can do
/// this without touching the operator's real state tree.
#[test]
fn a_daemon_that_cannot_boot_is_reported_without_waiting_out_the_ceiling() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("a.js"), "export function f() {}\n").unwrap();
    let db = dir.path().join("graph.lbug");

    no_daemon_cmd()
        .env("XDG_STATE_HOME", &state)
        .args(["index", "--repo"])
        .arg(&repo)
        .arg("--db")
        .arg(&db)
        .assert()
        .success();

    // Read+execute but not write: the daemon can traverse it and cannot create
    // its instance directory under it.
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();

    let boot_ceiling = Duration::from_secs(30);
    let started = std::time::Instant::now();
    let output = daemon_cmd()
        .env("XDG_STATE_HOME", &state)
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "30")
        .args(["search", "f", "--db"])
        .arg(&db)
        .timeout(boot_ceiling + Duration::from_secs(60))
        .output()
        .unwrap();
    let elapsed = started.elapsed();

    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    // The launcher's own verdict arrives in milliseconds. Half the ceiling is a
    // deliberately loose bound — the point is that the wait is not the ceiling.
    assert!(
        elapsed < boot_ceiling / 2,
        "a daemon known to be dead was waited on for {elapsed:?} against a 30s \
         boot ceiling; the failure channel is not connected.\nstderr:\n{stderr}"
    );

    // And the report must say what actually happened, not merely that time ran
    // out — the launcher's stderr was going to /dev/null.
    assert!(
        stderr.contains("will not become healthy"),
        "the failure must be attributed to the launcher exiting, not to a \
         timeout:\n{stderr}"
    );
    assert!(
        flatten_diagnostic(&stderr).contains("Permission denied"),
        "and it must carry the launcher's own reason:\n{stderr}"
    );
    assert!(
        !stderr.contains("did not become healthy and attest"),
        "the ceiling message must not be what the user sees when the answer \
         was knowable immediately:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn missing_socket_retains_live_writer_evidence_across_repeated_status_calls() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("status-fixture.lbug");
    write_test_repo(&repo);
    create_db(&repo, &db);
    let _guard = DaemonGuard::new(&db);
    start_daemon(&db);
    let instance = nestweaver_daemon::instance_id_from_db_path(&db);
    let socket = nestweaver_daemon::socket_path(&instance);
    let pidfile = nestweaver_daemon::pidfile_path(&instance);
    let pid_before = std::fs::read(&pidfile).unwrap();
    let healthy = daemon_action_cmd(&db, "status")
        .arg("--json")
        .output()
        .unwrap();
    assert!(healthy.status.success());
    let healthy: serde_json::Value = serde_json::from_slice(&healthy.stdout).unwrap();
    assert_eq!(healthy["state"], "running");
    // Restore before DaemonGuard drops, including during assertion unwinding.
    struct RestoreSocket(std::path::PathBuf, std::path::PathBuf);
    impl Drop for RestoreSocket {
        fn drop(&mut self) {
            let _ = std::fs::rename(&self.0, &self.1);
        }
    }
    let displaced = socket.with_extension("hidden-test");
    std::fs::rename(&socket, &displaced).unwrap();
    let restore = RestoreSocket(displaced, socket.clone());
    for _ in 0..2 {
        // Unhealthy is exit 69 (EX_UNAVAILABLE), not success: a script
        // checking `daemon status` must see that something needs attention.
        daemon_action_cmd(&db, "status")
            .assert()
            .code(69)
            .stdout(contains("Daemon is running but UNREACHABLE"));
        let output = daemon_action_cmd(&db, "status")
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(69));
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["state"], "running_but_unreachable");
        assert_eq!(report["evidence"], "database_write_lock");
        assert_eq!(report["db_path"], db.to_string_lossy().as_ref());
        assert_eq!(std::fs::read(&pidfile).unwrap(), pid_before);
        assert!(!socket.exists());
    }
    let other = dir.path().join("other-instance.lbug");
    let output = daemon_action_cmd(&other, "status")
        .arg("--json")
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["state"], "not_running");
    drop(restore);
    daemon_action_cmd(&db, "status")
        .assert()
        .success()
        .stdout(contains("Daemon is running"));
}

#[cfg(unix)]
#[test]
fn displaced_watch_controller_exits_without_stopping_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("watch-lifecycle.lbug");
    write_test_repo(&repo);
    create_db(&repo, &db);
    let _daemon = DaemonGuard::new(&db);
    start_daemon(&db);
    struct Controller(std::process::Child);
    impl Drop for Controller {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let spawn = |force: bool| {
        let mut command = StdCommand::new(bin_path());
        command
            .args([
                "watch",
                repo.to_str().unwrap(),
                "--db",
                db.to_str().unwrap(),
            ])
            .env_remove("NESTWEAVER_NO_DAEMON")
            .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if force {
            command.arg("--force");
        }
        Controller(command.spawn().unwrap())
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut client = rt
        .block_on(nestweaver_client::DaemonClient::connect_existing(&db))
        .unwrap();
    let observe = |client: &mut nestweaver_client::DaemonClient| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), client.health_check()).await
        })
        .unwrap()
        .unwrap()
        .watcher
    };
    // Holder/queue/watcher age are live JSON runtime fields. Typed graph
    // counts correctly refuse a stale observation after watcher publication.
    let live_status = |client: &mut nestweaver_client::DaemonClient| {
        let response = rt
            .block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(3),
                    client
                        .inner_mut()
                        .brain_status_json(nestweaver_proto::JsonRequest {
                            args_json: "{}".into(),
                        }),
                )
                .await
            })
            .unwrap()
            .unwrap()
            .into_inner();
        serde_json::from_str::<serde_json::Value>(&response.result_json).unwrap()
    };
    let wait_registration = |client: &mut nestweaver_client::DaemonClient, previous: u64| {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(watcher) = observe(client)
                && watcher.id != previous
            {
                return watcher;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "watch registration did not appear"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut first = spawn(false);
    let original = wait_registration(&mut client, 0);
    assert_eq!(original.kind, "code");
    assert_eq!(original.controller_pid, Some(first.0.id() as i32));
    // Exercise real inotify/FSEvents delivery before replacement. Search the
    // live daemon store, never a concurrently opened database snapshot.
    let wait_symbol =
        |client: &mut nestweaver_client::DaemonClient, name: &str, expected_path: Option<&str>| {
            let deadline = std::time::Instant::now() + Duration::from_secs(25);
            loop {
                let response = rt
                    .block_on(async {
                        tokio::time::timeout(
                            Duration::from_secs(3),
                            client
                                .inner_mut()
                                .search_symbols(nestweaver_proto::JsonRequest {
                                    args_json: serde_json::json!({"query": name, "limit": 100})
                                        .to_string(),
                                }),
                        )
                        .await
                    })
                    .unwrap()
                    .unwrap()
                    .into_inner();
                let symbols: Vec<nestweaver_engine::SymbolCandidate> =
                    serde_json::from_str(&response.result_json).unwrap();
                let matches: Vec<_> = symbols
                    .iter()
                    .filter(|symbol| symbol.name == name)
                    .collect();
                let correct = match expected_path {
                    Some(path) => matches.len() == 1 && matches[0].file_path.ends_with(path),
                    None => matches.is_empty(),
                };
                if correct {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "watch event not reflected for {name}: {symbols:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        };
    let event_file = repo.join("lifecycle-event.js");
    std::fs::write(&event_file, "function lifecycleCreated() { return 1; }").unwrap();
    wait_symbol(&mut client, "lifecycleCreated", Some("lifecycle-event.js"));
    std::fs::write(&event_file, "function lifecycleEdited() { return 222; }").unwrap();
    wait_symbol(&mut client, "lifecycleEdited", Some("lifecycle-event.js"));
    wait_symbol(&mut client, "lifecycleCreated", None);
    let renamed = repo.join("lifecycle-renamed.js");
    std::fs::rename(&event_file, &renamed).unwrap();
    wait_symbol(&mut client, "lifecycleEdited", Some("lifecycle-renamed.js"));
    let atomic = repo.join("atomic-save.tmp");
    std::fs::write(&atomic, "function lifecycleAtomicSave() { return 3333; }").unwrap();
    std::fs::rename(&atomic, &renamed).unwrap();
    wait_symbol(
        &mut client,
        "lifecycleAtomicSave",
        Some("lifecycle-renamed.js"),
    );
    wait_symbol(&mut client, "lifecycleEdited", None);
    // Metadata-only changes preserve the indexed symbol and leave the watcher
    // idle after a debounce window; registration age keeps advancing separately.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&renamed).unwrap().permissions().mode();
    std::fs::set_permissions(&renamed, std::fs::Permissions::from_mode(mode ^ 0o100)).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    wait_symbol(
        &mut client,
        "lifecycleAtomicSave",
        Some("lifecycle-renamed.js"),
    );
    // Symbol visibility precedes publication cleanup. Wait for the actual
    // idle state instead of treating a fixed debounce sleep as a drain fence.
    let idle_deadline = std::time::Instant::now() + Duration::from_secs(25);
    loop {
        let status = live_status(&mut client);
        let holder = status["write_holder"].as_str().expect("live write holder");
        let queued = status["write_queue_depth"]
            .as_u64()
            .expect("live write queue");
        if holder.is_empty() && queued == 0 {
            assert!(
                status["watcher"]["age_seconds"]
                    .as_u64()
                    .expect("live watcher age")
                    >= 3
            );
            break;
        }
        assert!(
            std::time::Instant::now() < idle_deadline,
            "metadata event did not drain: holder={holder}, queued={queued}",
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::fs::remove_file(&renamed).unwrap();
    wait_symbol(&mut client, "lifecycleAtomicSave", None);
    let mut second = spawn(true);
    let replacement = wait_registration(&mut client, original.id);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = first.0.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "displaced controller stayed alive"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(observe(&mut client).unwrap().id, replacement.id);
    assert!(second.0.try_wait().unwrap().is_none());
    // Explicit administrative stop also terminates an external controller.
    assert!(rt.block_on(client.stop_watch()).unwrap().ok);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = second.0.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "stopped controller stayed alive"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(observe(&mut client).is_none());
    let idle = live_status(&mut client);
    assert_eq!(idle["write_queue_depth"], 0);
    assert_eq!(idle["write_holder"], "");
    assert!(!sidecar_path(&db, ".index-dirty").exists());
    let mut third = spawn(false);
    let _ = wait_registration(&mut client, 0);
    stop_daemon(&db);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = third.0.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "disconnected controller stayed alive"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn live_daemon_reloads_repo_eligibility_without_sha_or_pid_change() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("policy.lbug");
    let config = dir.path().join("instance.toml");
    write_test_repo(&repo);
    // Exercise macOS /var -> /private/var behavior on every Unix platform:
    // configuration names an alias while daemon admission canonicalizes it.
    #[cfg(unix)]
    let repo = {
        let alias = dir.path().join("repo-alias");
        std::os::unix::fs::symlink(&repo, &alias).unwrap();
        alias
    };
    let head = StdCommand::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repo)
        .output()
        .unwrap()
        .stdout;
    let write_config = |exclude: &str| {
        std::fs::write(
            &config,
            format!(
                r#"
instance_id = "policy-test"
[snapshot_storage]
backend = "local"
path = "{root}/storage"
[workspace]
backend = "local"
path = "{root}/workspace"
[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"
[git]
credential_method = "gh"
[[repos]]
url = "file://{repo}"
name = "repo"
exclude = {exclude}
"#,
                root = dir.path().display(),
                repo = repo.display()
            ),
        )
        .unwrap();
    };
    let index = || {
        daemon_cmd()
            .args([
                "index",
                "--repo",
                repo.to_str().unwrap(),
                "--db",
                db.to_str().unwrap(),
                "--config",
                config.to_str().unwrap(),
            ])
            .assert()
            .success();
    };
    write_config("[]");
    let _guard = DaemonGuard::new(&db);
    index();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut client = rt
        .block_on(nestweaver_client::DaemonClient::connect_existing(&db))
        .unwrap();
    let pid = rt.block_on(client.health_check()).unwrap().pid;
    let count_greet = |client: &mut nestweaver_client::DaemonClient| {
        let response = rt
            .block_on(
                client
                    .inner_mut()
                    .search_symbols(nestweaver_proto::JsonRequest {
                        args_json: r#"{"query":"greet","limit":100}"#.into(),
                    }),
            )
            .unwrap()
            .into_inner();
        let symbols: Vec<nestweaver_engine::SymbolCandidate> =
            serde_json::from_str(&response.result_json).unwrap();
        symbols
            .iter()
            .filter(|symbol| symbol.name == "greet")
            .count()
    };
    assert_eq!(count_greet(&mut client), 1);
    for (exclude, expected) in [(r#"["main.js"]"#, 0), ("[]", 1)] {
        write_config(exclude);
        index();
        assert_eq!(count_greet(&mut client), expected);
        // Eligibility inventory is graph-derived, unlike live holder/queue
        // telemetry. Await an explicitly current completed observation after
        // the index publication, preserving all exact policy/identity checks.
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        let status = loop {
            let response = rt
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(3),
                        client
                            .inner_mut()
                            .brain_status_json(nestweaver_proto::JsonRequest {
                                args_json: "{}".into(),
                            }),
                    )
                    .await
                })
                .expect("status RPC remains bounded");
            match response {
                Ok(response) => {
                    let status: serde_json::Value =
                        serde_json::from_str(&response.into_inner().result_json).unwrap();
                    if status["status_observation"]["stale"] == false {
                        break status;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "no current eligibility observation after indexing: {status}"
                    );
                }
                Err(error) if error.code() == tonic::Code::Unavailable => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "eligibility observation stayed unavailable: {error}"
                    );
                }
                Err(error) => panic!("eligibility status RPC failed: {error}"),
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let inventory = &status["repos"][0]["exclusion_inventory"];
        assert_eq!(
            inventory["patterns"],
            serde_json::from_str::<serde_json::Value>(exclude).unwrap()
        );
        assert_eq!(
            inventory["tracked_files"],
            if expected == 0 { 1 } else { 0 }
        );
        assert_eq!(rt.block_on(client.health_check()).unwrap().pid, pid);
        assert_eq!(
            StdCommand::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
            head
        );
    }
    // Direct RPC bypasses CLI prevalidation: the live daemon itself must
    // reject invalid edits before registering a watcher or indexing anything.
    for invalid in ["not valid TOML [", ""] {
        if invalid.is_empty() {
            write_config(r#"["["]"#);
        } else {
            std::fs::write(&config, invalid).unwrap();
        }
        assert!(
            rt.block_on(
                client
                    .inner_mut()
                    .index_repo(nestweaver_proto::IndexRepoRequest {
                        repo_path: repo.to_string_lossy().into_owned(),
                        ..Default::default()
                    })
            )
            .is_err()
        );
        assert!(
            rt.block_on(client.watch_code(repo.to_str().unwrap(), ""))
                .is_err()
        );
        assert!(
            rt.block_on(client.health_check())
                .unwrap()
                .watcher
                .is_none()
        );
        assert_eq!(count_greet(&mut client), 1);
    }
    write_config("[]");
    assert_eq!(rt.block_on(client.health_check()).unwrap().pid, pid);
}

// ── nw-512: manifest entry files must reach dead-code on every route ──────
//
// `dead_code`'s MCP tool ran `detect_dead_code_cancellable`, which hard-codes
// an EMPTY manifest map. Every route that ends at that tool — the default CLI
// (the daemon prints what the tool returned), MCP direct, and MCP-via-daemon —
// therefore walked with no manifest-declared entry files at all. `main`, `bin`,
// `exports` and `browser` entries are reachability ROOTS, so their absence does
// not merely change the answer, it makes it WRONG in exactly one direction:
// code reachable only from a package entry point gets reported as dead, on a
// command whose output is a list of symbols to delete.
//
// Reproduced on the shipped 10.0.3 binary against a fixture whose
// `packages/glue/package.json` declares `"main": "glue_entry.js"`: the default
// route reported `glueInit` unreachable over a database whose own sidecar
// named that file as an entry point.
//
// The assertion is therefore on the CORRECT answer — manifest-declared entry
// files are honoured — and not on agreement with `--no-daemon`. That bypass is
// checked here only because it still exists and must not diverge; it is not
// the reference implementation, and nothing below treats it as one.
//
// ES export visibility does not seed execution. Without a manifest, the entry
// function, its exported downstream helper, and the orphan must all be dead.
// Adding `main` must reach the entry and helper while leaving the orphan dead.
//
// The `daemon_` prefix is load-bearing: the main Linux CI job runs
// `--skip daemon_` and a separate job runs `-- daemon_`.
#[test]
fn daemon_dead_code_honors_manifest_entry_files_on_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("manifest-entry").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[
            (
                "packages/glue/glue_entry.js",
                "import { helperCalledOnlyByEntry } from './helper.js';\n\
                 function glueInit() { return helperCalledOnlyByEntry(); }\n",
            ),
            (
                "packages/glue/helper.js",
                "export function helperCalledOnlyByEntry() { return 1; }\n",
            ),
            (
                "packages/glue/orphan.js",
                "function unreferencedOrphan() { return 2; }\n",
            ),
        ],
    );
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    // Every route, named by how a user actually reaches it.
    let unreachable_from_cli = |cmd: &mut Command| -> Vec<String> {
        let output = cmd
            .args([
                "dead-code",
                "--db",
                &db_path.display().to_string(),
                "--json",
            ])
            .output()
            .expect("dead-code must run");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let value: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("dead-code --json must emit JSON ({e}): {stdout}"));
        assert!(
            value.get("refused").and_then(|v| v.as_bool()) != Some(true),
            "the fixture must not trip the resolver-generation refusal, or \
             every assertion below is vacuous: {value}"
        );
        value["unreachable_symbols"]
            .as_array()
            .unwrap_or_else(|| panic!("dead-code --json must list symbols: {value}"))
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_string))
            .collect()
    };
    let unreachable_from_mcp = |mode: McpMode| -> Vec<String> {
        let output = mcp_tool_call_in_mode(
            &db_path,
            "dead_code",
            // Bypass the response cache so each route computes its own
            // answer. Without this a later route could be served the earlier
            // route's cached bytes and agree with it by construction.
            serde_json::json!({ "no_cache": true }),
            mode,
        );
        let response = output
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value.get("id") == Some(&serde_json::json!(2)))
            .unwrap_or_else(|| panic!("tools/call response missing from: {output}"));
        assert_eq!(
            response["result"]["isError"],
            serde_json::json!(false),
            "dead_code must succeed: {response}"
        );
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("dead_code must return text content: {response}"));
        let value: serde_json::Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("dead_code content must be JSON ({e}): {text}"));
        value["unreachable_symbols"]
            .as_array()
            .unwrap_or_else(|| panic!("dead_code must list symbols: {value}"))
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_string))
            .collect()
    };

    let collect_routes = || {
        [
            (
                "default CLI (daemon)",
                unreachable_from_cli(&mut daemon_cmd()),
            ),
            ("MCP direct", unreachable_from_mcp(McpMode::Direct)),
            ("MCP via daemon", unreachable_from_mcp(McpMode::Daemon)),
            // The `--no-daemon` bypass. Checked so it cannot drift while it still
            // exists; it is NOT the baseline the others are compared against.
            (
                "CLI bypass (--no-daemon)",
                unreachable_from_cli(&mut no_daemon_cmd()),
            ),
        ]
    };

    assert!(!repo_dir.join("packages/glue/package.json").exists());
    let without_manifest = collect_routes();
    for (route, unreachable) in &without_manifest {
        for private in ["glueInit", "unreferencedOrphan", "helperCalledOnlyByEntry"] {
            assert!(
                unreachable.iter().any(|name| name == private),
                "{route}: without a manifest the private control {private} must be unreachable: {unreachable:?}"
            );
        }
    }
    std::fs::write(
        repo_dir.join("packages/glue/package.json"),
        r#"{"name":"glue","version":"1.0.0","main":"glue_entry.js"}"#,
    )
    .unwrap();
    // Re-index inside the SAME daemon session. The manifest sidecar is
    // generation-bound, and the live daemon holds an open store — so a fix
    // that only works against a freshly opened database, or only against the
    // sidecar written by the cold index before the daemon existed, is caught
    // here rather than in production.
    daemon_cmd()
        .args([
            "index",
            "--force",
            "--repo",
            &repo_dir.display().to_string(),
            "--db",
            &db_path.display().to_string(),
        ])
        .assert()
        .success();

    let routes = collect_routes();

    for (route, unreachable) in &routes {
        assert!(
            unreachable.iter().any(|name| name == "unreferencedOrphan"),
            "{route}: the control symbol must be reported dead, or this \
             fixture proves nothing about the two below. Got: {unreachable:?}"
        );
        assert!(
            !unreachable.iter().any(|name| name == "glueInit"),
            "{route}: `packages/glue/package.json` declares `glue_entry.js` as \
             its `main`, so `glueInit` is a reachability ROOT and must never \
             appear on a list of symbols to delete. Got: {unreachable:?}"
        );
        assert!(
            !unreachable
                .iter()
                .any(|name| name == "helperCalledOnlyByEntry"),
            "{route}: the exported helper remains an independently live public \
             API root. Got: {unreachable:?}"
        );
    }

    for (route, unreachable) in &without_manifest[1..] {
        let mut this = unreachable.clone();
        let mut first = without_manifest[0].1.clone();
        this.sort();
        first.sort();
        assert_eq!(
            this, first,
            "{route} disagrees with the pre-manifest control population"
        );
    }

    // And the routes agree with each other, not merely with the contract
    // above — four routes over one database must be one answer.
    for (route, unreachable) in &routes[1..] {
        let mut this = unreachable.clone();
        let mut first = routes[0].1.clone();
        this.sort();
        first.sort();
        assert_eq!(
            this, first,
            "{route} disagrees with {} over the same database",
            routes[0].0
        );
    }
}

// ── nw-500: a failed manifest load is disclosed, on every route ───────────
//
// A manifest sidecar that EXISTS and cannot be read drops every
// manifest-declared entry file from the reachability seed. That is the same
// one-directional, unrecoverable failure that already makes `dead-code` REFUSE
// on a resolver-stale graph: a missing root can only move a LIVE symbol onto a
// deletion list. Before this it degraded silently — `.unwrap_or_default()`
// turned "unreadable" into "no manifests" and nothing said so.
//
// The disclosure is deliberately TWO signals. `coverage: "degraded"` is the
// field this response already uses for "the walk did not see everything"
// (undecodable rows, a seedless BFS), so every consumer already branching on
// it catches this with no new key to learn; `manifest_load_error` names WHICH
// degradation occurred, because `coverage` alone cannot distinguish them —
// the same reason nw-435 added `languages_without_entry_points` beside
// `undecodable_symbols`.
#[test]
fn daemon_dead_code_discloses_a_failed_manifest_load_on_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("manifest-disclosure").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[
            (
                "package.json",
                r#"{"name":"disclosed","version":"1.0.0","main":"entry.js"}"#,
            ),
            ("entry.js", "export function entryMain() { return 1; }\n"),
        ],
    );
    create_db(&repo_dir, &db_path);

    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let manifest_sidecar = nestweaver_engine::manifest_cache_path(&db_path);
    assert!(
        manifest_sidecar.exists(),
        "precondition: the index must have written a manifest sidecar, or \
         corrupting it below tests nothing"
    );

    let cli_payload = |cmd: &mut Command| -> serde_json::Value {
        let output = cmd
            .args([
                "dead-code",
                "--db",
                &db_path.display().to_string(),
                "--json",
            ])
            .output()
            .expect("dead-code must run");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("dead-code --json must emit JSON ({e}): {stdout}"))
    };
    let mcp_payload = |mode: McpMode| -> serde_json::Value {
        let output = mcp_tool_call_in_mode(
            &db_path,
            "dead_code",
            serde_json::json!({ "no_cache": true }),
            mode,
        );
        let response = output
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value.get("id") == Some(&serde_json::json!(2)))
            .unwrap_or_else(|| panic!("tools/call response missing from: {output}"));
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("dead_code must return text content: {response}"));
        serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("dead_code content must be JSON ({e}): {text}"))
    };

    // COUNTERWEIGHT, taken first: a sidecar that loads cleanly must add NO
    // disclosure anywhere. A signal that is always on is not a signal.
    for (route, payload) in [
        ("default CLI (daemon)", cli_payload(&mut daemon_cmd())),
        ("MCP direct", mcp_payload(McpMode::Direct)),
        ("MCP via daemon", mcp_payload(McpMode::Daemon)),
        (
            "CLI bypass (--no-daemon)",
            cli_payload(&mut no_daemon_cmd()),
        ),
    ] {
        assert!(
            payload.get("manifest_load_error").is_none(),
            "{route}: a healthy manifest load must add no disclosure: {payload}"
        );
    }

    // Now make the sidecar present-and-unreadable. Absent is a DIFFERENT
    // state — the normal one for a graph with no manifests indexed yet — and
    // is covered by `manifest::tests::
    // a_corrupt_manifest_sidecar_is_disclosed_and_an_absent_one_is_not`,
    // which asserts it stays silent.
    std::fs::write(&manifest_sidecar, b"{ this is not an artifact envelope").unwrap();

    for (route, payload) in [
        ("default CLI (daemon)", cli_payload(&mut daemon_cmd())),
        ("MCP direct", mcp_payload(McpMode::Direct)),
        ("MCP via daemon", mcp_payload(McpMode::Daemon)),
        (
            "CLI bypass (--no-daemon)",
            cli_payload(&mut no_daemon_cmd()),
        ),
    ] {
        let disclosure = payload
            .get("manifest_load_error")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| {
                panic!(
                    "{route}: the manifest sidecar exists and cannot be read, \
                     which drops every entry point from the walk and moves \
                     live code onto this deletion list. That must be \
                     disclosed: {payload}"
                )
            });
        assert!(
            disclosure.contains("entry"),
            "{route}: the disclosure must say what was lost: {disclosure}"
        );
        assert_eq!(
            payload["coverage"],
            serde_json::json!("degraded"),
            "{route}: a lost seed set degrades coverage on the field this \
             response already uses for an incomplete walk: {payload}"
        );
    }

    // The text renderer must not be quieter than `--json` (the text/JSON
    // honesty contract). Checked on the default route, which renders the
    // payload the daemon's `dead_code` tool returned.
    let text_output = daemon_cmd()
        .args(["dead-code", "--db", &db_path.display().to_string()])
        .output()
        .expect("dead-code must run");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&text_output.stdout),
        String::from_utf8_lossy(&text_output.stderr)
    );
    assert!(
        text.contains("Coverage DEGRADED") && text.contains("entry"),
        "a developer reading a terminal must not be told less than one \
         parsing JSON:\n{text}"
    );
}

/// Autostart must not log "cleaning up" a pidfile whose flock is still held
/// by a live daemon. Counterweight: that daemon is still adopted.
#[test]
fn daemon_autostart_does_not_claim_stale_cleanup_when_pidfile_flock_is_live() {
    let scratch = pidfile_reap_scratch();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo_dir = scratch.path().join("repo");
    let source_db = scratch.path().join("src").join("test.lbug");
    std::fs::create_dir_all(source_db.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &source_db);
    let db_path = copy_graph_into(&source_db, scratch.path());

    let _guard = IsolatedDaemonGuard::new(&db_path, &home);
    let mut start = daemon_action_cmd(&db_path, "start");
    isolate_nestweaver_cmd(&mut start, &home);
    start.assert().success();

    let pidfile = isolated_pidfile(&home, &db_path);
    let before = std::fs::read(&pidfile).expect("live daemon must own a pidfile");
    let before_meta = std::fs::metadata(&pidfile).unwrap();

    let mut status = daemon_cmd();
    isolate_nestweaver_cmd(&mut status, &home);
    let output = status
        .args([
            "brain",
            "status",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "live-flock autostart must adopt the incumbent: {stderr}"
    );
    assert!(
        !stderr.contains("unowned daemon pidfile is stale — cleaning up"),
        "a pidfile whose flock is held must not be treated as stale-cleaned:\n{stderr}"
    );
    assert_eq!(
        std::fs::read(&pidfile).unwrap(),
        before,
        "live-flock pidfile contents must be left alone"
    );
    assert_eq!(
        std::fs::metadata(&pidfile).unwrap().modified().unwrap(),
        before_meta.modified().unwrap(),
        "live-flock pidfile mtime must be left alone"
    );

    let mut stop = daemon_action_cmd(&db_path, "stop");
    isolate_nestweaver_cmd(&mut stop, &home);
    report_stop_failure(stop_daemon_checked_with(stop));
}

/// Unlinking and rewriting the pidfile pathname replaces the inode. The live
/// daemon still holds flock on the original, so autostart can lock the
/// replacement. That must adopt the incumbent — never log stale-cleanup.
#[test]
fn daemon_autostart_does_not_claim_stale_cleanup_after_pidfile_inode_replacement() {
    let scratch = pidfile_reap_scratch();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo_dir = scratch.path().join("repo");
    let source_db = scratch.path().join("src").join("test.lbug");
    std::fs::create_dir_all(source_db.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &source_db);
    let db_path = copy_graph_into(&source_db, scratch.path());

    let _guard = IsolatedDaemonGuard::new(&db_path, &home);
    let mut start = daemon_action_cmd(&db_path, "start");
    isolate_nestweaver_cmd(&mut start, &home);
    start.assert().success();

    let pidfile = isolated_pidfile(&home, &db_path);
    std::fs::remove_file(&pidfile).expect("unlink live daemon pidfile pathname");
    std::fs::write(&pidfile, "replacement\n").expect("rewrite pidfile onto a new inode");

    let mut status = daemon_cmd();
    isolate_nestweaver_cmd(&mut status, &home);
    let output = status
        .args([
            "brain",
            "status",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "inode-replaced pidfile must still adopt the live daemon: {stderr}"
    );
    assert!(
        !stderr.contains("unowned daemon pidfile is stale — cleaning up"),
        "a live daemon whose pidfile pathname was replaced must not be \
         described as stale-cleaned:\n{stderr}"
    );

    let mut stop = daemon_action_cmd(&db_path, "stop");
    isolate_nestweaver_cmd(&mut stop, &home);
    report_stop_failure(stop_daemon_checked_with(stop));
}

/// nw-528 regression test: alternating queries across TWO isolated temp
/// `--db` fixtures must keep BOTH daemons alive. Autostart must not treat one
/// database's live daemon as "unowned/stale" merely because the CLI's most
/// recent invocation targeted a DIFFERENT database — the fix (owner-proof
/// unlink 53ffb3eb, live-daemon adoption 66c895f9) already landed; this adds
/// the DONE WHEN coverage that was missing (see nw-528).
#[test]
fn daemon_autostart_keeps_both_daemons_alive_when_alternating_temp_dbs() {
    let scratch = pidfile_reap_scratch();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let repo_a = scratch.path().join("repo-a");
    let repo_b = scratch.path().join("repo-b");
    write_test_repo(&repo_a);
    write_test_repo(&repo_b);

    let db_a = scratch.path().join("a.lbug");
    let db_b = scratch.path().join("b.lbug");
    create_db(&repo_a, &db_a);
    create_db(&repo_b, &db_b);

    let _guard_a = IsolatedDaemonGuard::new(&db_a, &home);
    let _guard_b = IsolatedDaemonGuard::new(&db_b, &home);

    let pidfile_a = isolated_pidfile(&home, &db_a);
    let pidfile_b = isolated_pidfile(&home, &db_b);

    let mut pid_a: Option<String> = None;
    let mut pid_b: Option<String> = None;
    let mut warned = false;

    for round in 0..4 {
        for (db_path, pidfile, remembered) in [
            (&db_a, &pidfile_a, &mut pid_a),
            (&db_b, &pidfile_b, &mut pid_b),
        ] {
            let mut search = daemon_cmd();
            isolate_nestweaver_cmd(&mut search, &home);
            // nw-528 flake fix: `isolate_nestweaver_cmd` sets a 5s ephemeral
            // idle timeout, deliberately short for the tests it was written
            // for. THIS test alternates between two DBs across several
            // rounds plus a kill/respawn counterweight; on a loaded CI
            // runner (e.g. booting the other DB's daemon) a >5s gap between
            // uses of one DB would let it idle-exit, changing its PID and
            // producing a false "PID must stay stable" failure that has
            // nothing to do with the pidfile-reap regression this test
            // guards. Override to a budget this test's own runtime can't
            // plausibly exceed between touches of the same DB.
            search.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "120");
            let output = search
                .args(["search", "fn", "--db", &db_path.display().to_string()])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "round {round} search against {db_path:?} must succeed: {stderr}"
            );
            if stderr.contains("unowned daemon pidfile is stale — cleaning up") {
                warned = true;
            }
            let pid = std::fs::read_to_string(pidfile)
                .unwrap_or_else(|e| panic!("{db_path:?} must own a pidfile after search: {e}"))
                .trim()
                .to_string();
            match remembered {
                Some(prev) => assert_eq!(
                    &pid, prev,
                    "{db_path:?}'s daemon PID must stay stable across alternation \
                     (round {round}) — a PID change means the other DB's autostart \
                     reaped and respawned it"
                ),
                None => *remembered = Some(pid),
            }
        }
    }

    assert!(
        !warned,
        "alternating search across two isolated temp DBs must not log \
         stale-pidfile cleanup for either daemon"
    );

    // ── COUNTERWEIGHT: a genuinely dead daemon is still reaped for real, and
    // the OTHER database's daemon is unaffected by that reap.
    let killed_pid: i32 = pid_a
        .as_ref()
        .unwrap()
        .parse()
        .expect("recorded pid must be numeric");
    assert_eq!(
        unsafe { libc::kill(killed_pid, libc::SIGKILL) },
        0,
        "kill db_a's daemon"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while unsafe { libc::kill(killed_pid, 0) } == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut revive = daemon_cmd();
    isolate_nestweaver_cmd(&mut revive, &home);
    revive.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "120");
    let revive_output = revive
        .args(["search", "fn", "--db", &db_a.display().to_string()])
        .output()
        .unwrap();
    let revive_stderr = String::from_utf8_lossy(&revive_output.stderr);
    assert!(
        revive_output.status.success(),
        "autostart must respawn db_a's daemon after a real kill: {revive_stderr}"
    );
    assert!(
        revive_stderr.contains("unowned daemon pidfile is stale — cleaning up"),
        "a genuinely dead daemon's pidfile must still be reaped and logged: {revive_stderr}"
    );
    let revived_pid = std::fs::read_to_string(&pidfile_a)
        .expect("db_a must have a fresh pidfile after respawn")
        .trim()
        .to_string();
    assert_ne!(
        revived_pid,
        pid_a.unwrap(),
        "the respawned daemon must have a NEW pid, not the killed one"
    );

    let mut check_b = daemon_cmd();
    isolate_nestweaver_cmd(&mut check_b, &home);
    check_b.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "120");
    let check_b_output = check_b
        .args(["search", "fn", "--db", &db_b.display().to_string()])
        .output()
        .unwrap();
    assert!(check_b_output.status.success());
    assert_eq!(
        std::fs::read_to_string(&pidfile_b).unwrap().trim(),
        pid_b.unwrap(),
        "db_b's daemon must be unaffected by db_a's kill+respawn"
    );

    let mut stop_a = daemon_action_cmd(&db_a, "stop");
    isolate_nestweaver_cmd(&mut stop_a, &home);
    stop_a.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "120");
    report_stop_failure(stop_daemon_checked_with(stop_a));
    let mut stop_b = daemon_action_cmd(&db_b, "stop");
    isolate_nestweaver_cmd(&mut stop_b, &home);
    stop_b.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "120");
    report_stop_failure(stop_daemon_checked_with(stop_b));
}

/// A pidfile naming a dead process must be reaped for real (or the log must
/// not claim cleanup), and a healthy *copy* database must not go WAL-corrupt.
#[test]
fn daemon_autostart_reaps_dead_pidfile_without_wal_corrupt() {
    let scratch = pidfile_reap_scratch();
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo_dir = scratch.path().join("repo");
    let source_db = scratch.path().join("src").join("test.lbug");
    std::fs::create_dir_all(source_db.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &source_db);
    let db_path = copy_graph_into(&source_db, scratch.path());

    let pidfile = isolated_pidfile(&home, &db_path);
    std::fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
    let stale_pid = "2147483647";
    std::fs::write(&pidfile, stale_pid).unwrap();
    let before_mtime = std::fs::metadata(&pidfile).unwrap().modified().unwrap();

    let _guard = IsolatedDaemonGuard::new(&db_path, &home);
    let mut status = daemon_cmd();
    isolate_nestweaver_cmd(&mut status, &home);
    let output = status
        .env("NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS", "30")
        .args([
            "brain",
            "status",
            "--json",
            "--db",
            &db_path.display().to_string(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let combined = format!("{stdout}{stderr}");
    assert!(
        !combined.contains("db_wal_corrupt") && !combined.contains("checksum verification failed"),
        "reaping a dead pid must not WAL-corrupt a healthy copy DB:\n{combined}"
    );
    assert!(
        output.status.success(),
        "autostart against a healthy copy must succeed: {combined}"
    );
    assert!(
        nestweaver_daemon::lifecycle::db_wal_unreadable(&db_path).is_none(),
        "WAL must still be readable after pidfile reap"
    );

    let claimed = stderr.contains("unowned daemon pidfile is stale — cleaning up");
    let still_stale = std::fs::read_to_string(&pidfile)
        .ok()
        .is_some_and(|contents| contents.trim() == stale_pid);
    let same_mtime = std::fs::metadata(&pidfile)
        .ok()
        .is_some_and(|meta| meta.modified().ok() == Some(before_mtime));
    assert!(
        !(claimed && still_stale && same_mtime),
        "log claimed pidfile cleanup but the file still names pid={stale_pid} \
         with the same mtime — a no-op lie:\n{stderr}"
    );
    if claimed {
        let leftover = std::fs::read_to_string(&pidfile).unwrap_or_default();
        assert_ne!(
            leftover.trim(),
            stale_pid,
            "after claiming cleanup the stale pid must be gone: {leftover:?}"
        );
    }

    let mut stop = daemon_action_cmd(&db_path, "stop");
    isolate_nestweaver_cmd(&mut stop, &home);
    report_stop_failure(stop_daemon_checked_with(stop));
}

// ─── nw-690: summary / generate-guide route through a live daemon ───────────

/// `summary` in text mode read the daemon's `summaries` as a string after
/// nw-321 made it a list, so every answer fell through to a direct open that
/// fails while the daemon holds the write lock.
#[test]
fn summary_text_mode_is_served_by_the_running_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("sum").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let output = daemon_cmd()
        .args(["--stats", "summary", "--level", "file", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "summary must be served while the daemon runs\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.contains("(via daemon)"), "stderr: {stderr}");
    assert!(stdout.contains("main.js"), "stdout: {stdout}");
}

/// `generate-guide --config/--rules-from` skipped the daemon entirely. It now
/// sends both files' contents over the RPC; the daemon's answer must be the
/// same guide the direct route renders from the same inputs.
#[test]
fn generate_guide_with_config_and_rules_is_served_by_the_daemon_with_direct_parity() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("guide").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let config = dir.path().join("instance.toml");
    std::fs::write(
        &config,
        format!(
            "instance_id = \"default\"\n\n\
             [snapshot_storage]\nbackend = \"local\"\npath = \"{root}/snapshots\"\n\n\
             [workspace]\nbackend = \"local\"\npath = \"{root}/workspace\"\n\n\
             [inference]\nendpoint = \"http://localhost:11434\"\n\
             embedding_model = \"nomic-embed-text\"\nsummary_model = \"none\"\n\n\
             [git]\ncredential_method = \"gh\"\n\n\
             [[links]]\nfrom = \"guide-app\"\nto = \"guide-svc\"\n\
             type = \"http-api\"\ndescription = \"nw690 declared link\"\n",
            root = dir.path().display()
        ),
    )
    .unwrap();
    let rules = dir.path().join("rules.md");
    std::fs::write(
        &rules,
        "**HARD RULE:** Parity rule — nw690 custom rule body\n",
    )
    .unwrap();
    let guide_args = |cmd: &mut Command| {
        cmd.args(["--stats", "generate-guide", "--format", "agents-md", "--db"])
            .arg(&db_path)
            .arg("--config")
            .arg(&config)
            .arg("--rules-from")
            .arg(&rules);
    };

    let mut direct = no_daemon_cmd();
    guide_args(&mut direct);
    let direct = direct.output().unwrap();
    assert!(
        direct.status.success(),
        "direct guide: {}",
        String::from_utf8_lossy(&direct.stderr)
    );

    // The daemon is started WITH the same config: an explicit `--config` on
    // a client must match the running daemon's (nw-316), which is the
    // documented shape of a live instance.
    let _guard = DaemonGuard::new(&db_path);
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config)
        .assert()
        .success();
    let socket =
        nestweaver_daemon::socket_path(&nestweaver_daemon::instance_id_from_db_path(&db_path));
    wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || stop_daemon_noting_failure(&db_path),
    )
    .expect("daemon started with --config must accept connections");
    let mut routed = daemon_cmd();
    guide_args(&mut routed);
    let routed = routed.output().unwrap();
    let stdout = String::from_utf8_lossy(&routed.stdout);
    assert!(
        routed.status.success(),
        "guide with --config must be served while the daemon runs\nstderr: {}",
        String::from_utf8_lossy(&routed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&routed.stderr).contains("(via daemon)"),
        "the guide must come from the daemon, not a direct open: {}",
        String::from_utf8_lossy(&routed.stderr)
    );
    assert!(
        stdout.contains("nw690 declared link"),
        "config ignored: {stdout}"
    );
    assert!(
        stdout.contains("nw690 custom rule body"),
        "rules ignored: {stdout}"
    );
    assert_eq!(
        stdout,
        String::from_utf8_lossy(&direct.stdout),
        "daemon and direct routes must render the same guide"
    );

    // A well-formed invocation whose rules file exceeds the 1 MiB cap is a
    // state the command cannot satisfy: exit 1 (not usage 64), naming the
    // limit, and nothing is sent to the daemon.
    let big_rules = dir.path().join("big-rules.md");
    std::fs::write(&big_rules, "#".repeat(1024 * 1024 + 1)).unwrap();
    let oversized = daemon_cmd()
        .args(["generate-guide", "--format", "agents-md", "--db"])
        .arg(&db_path)
        .arg("--config")
        .arg(&config)
        .arg("--rules-from")
        .arg(&big_rules)
        .output()
        .unwrap();
    assert_eq!(
        oversized.status.code(),
        Some(1),
        "oversized --rules-from: {}",
        String::from_utf8_lossy(&oversized.stderr)
    );
    assert!(
        String::from_utf8_lossy(&oversized.stderr).contains("the maximum is"),
        "the refusal must name the limit: {}",
        String::from_utf8_lossy(&oversized.stderr)
    );
}

/// nw-550: a missing `context` seed exits 2 with the not-found envelope; its
/// message must be the root cause, not the gRPC "Internal error" wrap with the
/// answer repeated inside it.
#[test]
fn context_missing_seed_via_daemon_reports_only_the_root_cause() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("ctx").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let output = daemon_cmd()
        .args(["context", "definitelyNotASymbolXYZ", "--json", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["error"], "not found", "{payload}");
    let message = payload["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("definitelyNotASymbolXYZ"),
        "message must name the seed: {message}"
    );
    for wrap in ["RPC failed", "Internal error", "tool code_context failed"] {
        assert!(
            !message.contains(wrap),
            "message carries {wrap:?}: {message}"
        );
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Internal error"), "stderr: {stderr}");
}

/// nw-196: `brain refresh --json` itemises skipped notes with a per-row
/// `excluded_by_request`, and `--fail-on-skip` fails only on a row that was
/// NOT requested. `.brainignore` exclusions never fail the run.
#[test]
fn brain_refresh_json_and_fail_on_skip_honor_requested_exclusions_via_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db_path = dir.path().join("refresh").join("brain.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_vault(&vault);
    std::fs::write(vault.join(".brainignore"), "secret.md\n").unwrap();
    std::fs::write(vault.join("secret.md"), "# Secret\nexcluded on purpose\n").unwrap();
    std::fs::write(
        vault.join("big.md"),
        format!("# Big\n{}\n", "x".repeat(1024 * 1024 + 16)),
    )
    .unwrap();
    let _guard = DaemonGuard::new(&db_path);
    daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();

    let refresh = |extra: &[&str]| {
        daemon_cmd()
            .args(["brain", "refresh"])
            .arg(&vault)
            .arg("--db")
            .arg(&db_path)
            .args(extra)
            .output()
            .unwrap()
    };

    let output = refresh(&["--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("stdout must be one JSON document ({e}): {output:?}"));
    let rows = payload["skipped_files"].as_array().unwrap();
    let row = |name: &str| {
        rows.iter()
            .find(|row| row["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .unwrap_or_else(|| panic!("no skip row for {name}: {payload}"))
    };
    assert_eq!(row("secret.md")["excluded_by_request"], true, "{payload}");
    assert_eq!(row("big.md")["excluded_by_request"], false, "{payload}");
    assert_eq!(payload["coverage_status"], "degraded", "{payload}");

    let output = refresh(&["--fail-on-skip"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "an unrequested skip must fail the run: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Counterweight: with only the requested exclusion left, the flag passes.
    std::fs::remove_file(vault.join("big.md")).unwrap();
    let output = refresh(&["--fail-on-skip", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "a .brainignore exclusion must never fail the run: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["coverage_status"], "complete", "{payload}");
    assert_eq!(payload["excluded_by_request_count"], 1, "{payload}");
}

/// nw-693: a config-less `brain add --instance X` stamped Markdown derivation
/// records with the boot daemon's ambient "default", so after ANY daemon
/// restart `brain context` failed with ForeignRecord and a refresh could not
/// heal it. Records now carry the live instance; a legacy "default" stamp is
/// healed by the next refresh.
#[test]
fn configless_instance_vault_survives_a_daemon_restart_and_refresh_heals_a_default_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let db_path = dir.path().join("fr").join("brain.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("alpha.md"), "# Alpha\n\nalpha links [[Beta]].\n").unwrap();
    std::fs::write(vault.join("beta.md"), "# Beta\n\nbeta.\n").unwrap();
    let _guard = DaemonGuard::new(&db_path);
    daemon_cmd()
        .args(["brain", "add"])
        .arg(&vault)
        .arg("--db")
        .arg(&db_path)
        .args(["--instance", "nw693"])
        .assert()
        .success();
    let context = || {
        daemon_cmd()
            .args(["brain", "context", "Alpha", "--json", "--db"])
            .arg(&db_path)
            .output()
            .unwrap()
    };
    let assert_context_ok = |when: &str| {
        let output = context();
        assert!(
            output.status.success(),
            "brain context {when}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    assert_context_ok("before restart");

    stop_daemon(&db_path);
    assert_context_ok("after a daemon restart");

    // A sidecar written by an older daemon: the envelope says "default".
    stop_daemon(&db_path);
    let sidecar =
        std::path::PathBuf::from(format!("{}.markdown-derivation.json", db_path.display()));
    let mut envelope: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(envelope["data_instance_id"], "nw693", "{envelope}");
    envelope["data_instance_id"] = "default".into();
    std::fs::write(&sidecar, serde_json::to_vec(&envelope).unwrap()).unwrap();
    daemon_cmd()
        .args(["brain", "refresh"])
        .arg(&vault)
        .arg("--db")
        .arg(&db_path)
        .assert()
        .success();
    assert_context_ok("after the refresh healed a default-stamped record");
    let envelope: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(envelope["data_instance_id"], "nw693", "{envelope}");
}

/// nw-700 (7) / nw-680: while the manifest sidecar is owed, the RUNNING daemon
/// answers `suggest-links` with "not ready". The CLI read that answer as the
/// daemon being down and told the user to start a daemon that was running.
#[test]
fn suggest_links_with_owed_manifests_does_not_advise_starting_a_running_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("sl").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[
            ("main.js", "function greet(name) { return name; }\n"),
            ("package.json", "{\"name\":\"nw680\"}\n"),
        ],
    );
    create_db(&repo_dir, &db_path);
    // A corrupt manifest sidecar is evidence the daemon refuses to replace,
    // so the manifests stay owed. (nw-705: a malformed package.json no
    // longer does — it refuses only its own repo; see the test below.)
    std::fs::write(
        nestweaver_engine::manifest_cache_path(&db_path),
        b"corrupt evidence",
    )
    .unwrap();
    nestweaver_engine::manifest::mark_manifest_reconciliation_pending(&db_path, "nw680 fixture")
        .unwrap();
    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let output = daemon_cmd()
        .args(["suggest-links", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("manifest suggestions are not available yet"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("daemon unavailable") && !stderr.contains(" start`"),
        "must not advise starting a running daemon: {stderr}"
    );
}

/// nw-705: a repo whose manifest the daemon must refuse (here a malformed
/// package.json) no longer blocks `suggest-links` for every repo. Once the
/// daemon has rebuilt the rest, suggest-links answers and names the refused
/// repo with its remedy, and `brain status --json` carries the same row.
#[test]
fn suggest_links_names_a_repo_whose_manifest_the_daemon_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("sl").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_repo_files(
        &repo_dir,
        &[
            ("main.js", "function greet(name) { return name; }\n"),
            ("package.json", "{\"name\":\"nw705\"}\n"),
        ],
    );
    create_db(&repo_dir, &db_path);
    std::fs::write(repo_dir.join("package.json"), "{").unwrap();
    nestweaver_engine::manifest::mark_manifest_reconciliation_pending(&db_path, "nw705 fixture")
        .unwrap();
    let _guard = DaemonGuard::new(&db_path);
    start_daemon(&db_path);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let stdout = loop {
        let output = daemon_cmd()
            .args(["suggest-links", "--json", "--db"])
            .arg(&db_path)
            .output()
            .unwrap();
        if output.status.success() {
            break String::from_utf8_lossy(&output.stdout).to_string();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "suggest-links never answered: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let failures = value["manifest_failures"].as_array().expect(&stdout);
    assert_eq!(failures.len(), 1, "{stdout}");
    let remedy = failures[0]["remedy"].as_str().unwrap();
    assert!(
        remedy.starts_with("nestweaver index --repo ") && remedy.ends_with("repo"),
        "{remedy}"
    );

    let status = current_brain_status_json_via_daemon(&db_path);
    assert_eq!(
        status["manifest_failures"].as_array().map(Vec::len),
        Some(1),
        "{status}"
    );
}

/// nw-690 review (B1): `generate-guide --config/--rules-from` must never send
/// the caller's config or rules to a configured upstream. `brain_guide` is a
/// federated (Merge) tool, so the hybrid route forwarded the params, and the
/// raw TOML carried `[[upstream]] token`. A recording listener stands in for
/// the upstream: it must see no connection opened by the guide command.
#[test]
fn generate_guide_with_config_never_reaches_a_configured_upstream() {
    use std::io::Read;
    use std::sync::{Arc, Mutex};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let received = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let received = Arc::clone(&received);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut bytes = Vec::new();
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&buf[..n]);
                    }
                    received.lock().unwrap().push(bytes);
                });
            }
        });
    }

    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    let db_path = dir.path().join("guide-up").join("test.lbug");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    write_test_repo(&repo_dir);
    create_db(&repo_dir, &db_path);
    let config = dir.path().join("instance.toml");
    std::fs::write(
        &config,
        format!(
            "instance_id = \"default\"\n\n\
             [snapshot_storage]\nbackend = \"local\"\npath = \"{root}/snapshots\"\n\n\
             [workspace]\nbackend = \"local\"\npath = \"{root}/workspace\"\n\n\
             [inference]\nendpoint = \"http://localhost:11434\"\n\
             embedding_model = \"nomic-embed-text\"\nsummary_model = \"none\"\n\n\
             [git]\ncredential_method = \"gh\"\n\n\
             [[upstream]]\nname = \"recorder\"\nurl = \"http://127.0.0.1:{port}\"\n\
             token = \"NW690-SECRET-TOKEN\"\nmode = \"merge\"\n\n\
             [[links]]\nfrom = \"guide-app\"\nto = \"guide-svc\"\n\
             type = \"http-api\"\ndescription = \"nw690 upstream link\"\n",
            root = dir.path().display()
        ),
    )
    .unwrap();
    let rules = dir.path().join("rules.md");
    std::fs::write(&rules, "**HARD RULE:** Private — NW690-PRIVATE-RULE\n").unwrap();

    let _guard = DaemonGuard::new(&db_path);
    daemon_action_cmd(&db_path, "start")
        .arg("--config")
        .arg(&config)
        .assert()
        .success();
    let socket =
        nestweaver_daemon::socket_path(&nestweaver_daemon::instance_id_from_db_path(&db_path));
    wait_for_daemon_readiness(
        Duration::from_secs(10),
        Duration::from_millis(25),
        || std::os::unix::net::UnixStream::connect(&socket).map(drop),
        || stop_daemon_noting_failure(&db_path),
    )
    .expect("daemon started with --config must accept connections");
    // Let any connection the daemon itself opens at boot settle first.
    std::thread::sleep(Duration::from_millis(500));
    let before = received.lock().unwrap().len();

    let output = daemon_cmd()
        .args(["generate-guide", "--format", "agents-md", "--db"])
        .arg(&db_path)
        .arg("--config")
        .arg(&config)
        .arg("--rules-from")
        .arg(&rules)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("nw690 upstream link"), "{stdout}");
    assert!(stdout.contains("NW690-PRIVATE-RULE"), "{stdout}");
    assert!(!stdout.contains("NW690-SECRET-TOKEN"), "{stdout}");
    std::thread::sleep(Duration::from_millis(2500));
    let received = received.lock().unwrap();
    let during = &received[before..];
    assert!(
        during.is_empty(),
        "the guide command opened {} connection(s) to the upstream",
        during.len()
    );
    for bytes in received.iter() {
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("NW690-PRIVATE-RULE"),
            "rules reached the upstream"
        );
        assert!(
            !text.contains("nw690 upstream link"),
            "config reached the upstream"
        );
    }
}

// ── Disclosure of an unclean daemon exit ─────────────────────────────────────
//
// A daemon killed by a fatal signal used to leave the client with a bare
// transport error and the respawned daemon reporting a healthy status. These
// tests drive the debug-only `NESTWEAVER_TEST_SEGV_ON_TOOL` seam, which raises
// SIGSEGV inside the daemon while it serves the named tool, so nothing here
// depends on a real storage-engine fault.

/// A scratch home, an indexed database and the commands to drive its daemon
/// in isolation from every other daemon on the machine.
struct CrashScratch {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    db: std::path::PathBuf,
}

impl CrashScratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let db = dir.path().join("db").join("test.lbug");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        write_test_repo(&repo);
        create_db(&repo, &db);
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        Self {
            _dir: dir,
            home,
            db,
        }
    }

    /// A daemon-routed command. The idle timeout is long, so a daemon these
    /// tests respawn cannot idle out (a clean exit, which clears the record)
    /// between two assertions.
    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = daemon_cmd();
        isolate_nestweaver_cmd(&mut cmd, &self.home);
        cmd.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "300");
        cmd.env_remove("NESTWEAVER_TEST_SEGV_ON_TOOL");
        cmd.args(args).arg("--db").arg(&self.db);
        cmd
    }

    fn daemon(&self, action: &str) -> Command {
        let mut cmd = daemon_action_cmd(&self.db, action);
        isolate_nestweaver_cmd(&mut cmd, &self.home);
        cmd.env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "300");
        cmd.env_remove("NESTWEAVER_TEST_SEGV_ON_TOOL");
        cmd
    }

    fn guard(&self) -> IsolatedDaemonGuard {
        IsolatedDaemonGuard::new(&self.db, &self.home)
    }

    fn daemon_pid(&self) -> Option<i32> {
        std::fs::read_to_string(isolated_pidfile(&self.home, &self.db))
            .ok()
            .and_then(|text| text.trim().parse().ok())
    }

    /// The `daemon_unclean_exit` entry of `brain status --json`, if present.
    fn unclean_exit_warning(&self) -> Option<serde_json::Value> {
        let output = self.cmd(&["brain", "status", "--json"]).output().unwrap();
        assert!(
            output.status.success(),
            "brain status must stay exit 0: {output:?}"
        );
        let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        status["warnings"]
            .as_array()
            .expect("brain status --json always carries `warnings`")
            .iter()
            .find(|warning| warning["kind"] == "daemon_unclean_exit")
            .cloned()
    }

    fn status_text_stderr(&self) -> String {
        let output = self.cmd(&["brain", "status"]).output().unwrap();
        assert!(
            output.status.success(),
            "brain status must stay exit 0: {output:?}"
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    /// Start a daemon that will die on SIGSEGV the moment it serves `impact`,
    /// then run `impact` against it and return that command's output.
    #[cfg(debug_assertions)]
    fn crash_daemon_with_impact(&self) -> std::process::Output {
        self.daemon("start")
            .env("NESTWEAVER_TEST_SEGV_ON_TOOL", "brain_impact")
            .assert()
            .success();
        let pid = self.daemon_pid().expect("the daemon wrote its pidfile");
        let output = self.cmd(&["impact", "greet"]).output().unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || unsafe { libc::kill(pid, 0) }
                != 0),
            "the seam must have killed daemon {pid}"
        );
        output
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_daemon_killed_by_a_signal_mid_request_is_named_not_reported_as_transport() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    let output = scratch.crash_daemon_with_impact();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("nestweaver::daemon_engine_crashed"),
        "the crash must be a named diagnostic: {stderr}"
    );
    assert!(
        stderr.contains("storage engine crashed while answering") && stderr.contains("SIGSEGV"),
        "{stderr}"
    );
    assert!(
        stderr.contains("nestweaver backup restore") && stderr.contains("nestweaver index --repo"),
        "the diagnostic must carry both ways out: {stderr}"
    );
    assert!(
        !stderr.contains("transport error") && !stderr.contains("broken pipe"),
        "the bare transport error must not reach the user: {stderr}"
    );

    // The respawned daemon says what it replaced, in text and in JSON.
    let text = scratch.status_text_stderr();
    assert!(
        text.contains("was killed by SIGSEGV") && text.contains("storage engine crashed"),
        "{text}"
    );
    assert!(text.contains("nestweaver backup restore"), "{text}");
    assert!(
        text.contains("nestweaver publication rebuild"),
        "the warning must name the rebuild too: {text}"
    );
    let warning = scratch
        .unclean_exit_warning()
        .expect("brain status --json must carry the unclean-exit warning");
    assert_eq!(warning["exit"], "engine_crashed", "{warning}");
    assert_eq!(warning["signal"], "SIGSEGV", "{warning}");
    assert_eq!(warning["count"], 1, "{warning}");
    assert!(warning["at_unix"].as_u64().unwrap() > 1_600_000_000);
    assert!(warning["pid"].as_u64().unwrap() > 0);
}

/// The clearing rule: the record is kept until a daemon shuts down cleanly.
/// `daemon restart` is a clean shutdown whose state directory survives (the
/// client holds the spawnlock across it), so the successor reporting nothing
/// proves the shutdown cleared the record rather than a directory sweep.
#[cfg(debug_assertions)]
#[test]
fn a_clean_daemon_cycle_clears_the_crash_warning() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    scratch.crash_daemon_with_impact();
    assert!(
        scratch.unclean_exit_warning().is_some(),
        "precondition: the crash is being reported"
    );
    // Still reported on a second look: one status read does not consume it.
    assert!(scratch.unclean_exit_warning().is_some());

    scratch.daemon("restart").assert().success();
    assert_eq!(
        scratch.unclean_exit_warning(),
        None,
        "a daemon that shut down cleanly must take the warning with it"
    );
    assert!(
        !scratch.status_text_stderr().contains("previous daemon"),
        "and the text status must be quiet too"
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_second_crash_is_counted() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    scratch.crash_daemon_with_impact();
    // No clean shutdown in between: nothing is running, so `start` arms a
    // fresh daemon over the first crash's record.
    scratch.crash_daemon_with_impact();
    let warning = scratch.unclean_exit_warning().expect("still reported");
    assert_eq!(warning["count"], 2, "{warning}");
    assert_eq!(warning["exit"], "engine_crashed", "{warning}");
}

#[test]
fn a_deliberate_stop_and_an_idle_exit_leave_no_warning() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    scratch.daemon("start").assert().success();
    // A restart keeps the state directory (the client holds the spawnlock
    // across it), so the successor would find a sentinel the outgoing daemon
    // failed to remove.
    scratch.daemon("restart").assert().success();
    assert_eq!(
        scratch.unclean_exit_warning(),
        None,
        "`daemon restart` is a clean shutdown"
    );
    scratch.daemon("stop").assert().success();
    assert_eq!(
        scratch.unclean_exit_warning(),
        None,
        "`daemon stop` is a clean shutdown"
    );
    scratch.daemon("stop").assert().success();

    // An idle exit: autostart with a short idle window and wait it out.
    scratch
        .cmd(&["brain", "status"])
        .env("NESTWEAVER_EPHEMERAL_IDLE_TIMEOUT_SECS", "2")
        .assert()
        .success();
    let pid = scratch.daemon_pid().expect("autostart wrote a pidfile");
    assert!(
        wait_until(Duration::from_secs(30), || unsafe { libc::kill(pid, 0) }
            != 0),
        "the daemon must idle out"
    );
    assert_eq!(
        scratch.unclean_exit_warning(),
        None,
        "an idle exit is a clean shutdown"
    );
}

#[test]
fn a_sigkilled_daemon_is_reported_as_an_unexpected_exit_not_an_engine_crash() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    scratch.daemon("start").assert().success();
    let pid = scratch.daemon_pid().expect("the daemon wrote its pidfile");
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    assert!(
        wait_until(Duration::from_secs(10), || unsafe { libc::kill(pid, 0) }
            != 0),
        "SIGKILL must end daemon {pid}"
    );

    let warning = scratch
        .unclean_exit_warning()
        .expect("a killed daemon must be disclosed");
    assert_eq!(warning["exit"], "exited_unexpectedly", "{warning}");
    assert_eq!(warning["signal"], serde_json::Value::Null, "{warning}");
    assert_eq!(warning["pid"], pid, "{warning}");
    let text = scratch.status_text_stderr();
    assert!(text.contains("exited unexpectedly"), "{text}");
    assert!(
        !text.contains("engine crashed"),
        "an outside kill must not be blamed on the storage engine: {text}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn an_mcp_tool_call_that_crashes_the_daemon_returns_an_error_result() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();
    // The MCP session autostarts the daemon, which inherits the seam.
    let mut command = StdCommand::new(bin_path());
    command
        .args(["mcp", "--db"])
        .arg(&scratch.db)
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_UPSTREAM")
        .env("HOME", &scratch.home)
        .env("XDG_CONFIG_HOME", scratch.home.join("config"))
        .env("XDG_CACHE_HOME", scratch.home.join("cache"))
        .env("XDG_DATA_HOME", scratch.home.join("data"))
        .env("XDG_STATE_HOME", scratch.home.join("state"))
        .env("XDG_RUNTIME_DIR", scratch.home.join("runtime"))
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", scratch.home.join("sock"))
        .env("NESTWEAVER_TEST_SEGV_ON_TOOL", "brain_impact");
    #[cfg(not(target_os = "macos"))]
    command.env("NESTWEAVER_DAEMON_FORK", "1");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nestweaver mcp");
    let input = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "brain_impact", "arguments": {"symbol": "greet"}}}),
        // Answered only if the session survived the daemon's death.
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
    ]
    .iter()
    .map(|request| format!("{request}\n"))
    .collect::<String>();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("read mcp output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let frame = |id: u64| {
        frames
            .iter()
            .find(|frame| frame["id"] == id)
            .unwrap_or_else(|| panic!("no response for request {id}: {stdout}"))
    };

    let result = &frame(2)["result"];
    assert_eq!(result["isError"], true, "{stdout}");
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("storage engine crashed while answering") && text.contains("SIGSEGV"),
        "{text}"
    );
    assert!(
        text.contains("nestweaver backup restore") && text.contains("publication rebuild"),
        "the result must carry the remedy: {text}"
    );
    assert!(
        !text.contains("transport error") && !text.contains("broken pipe"),
        "{text}"
    );
    assert!(
        frame(3).get("result").is_some(),
        "the session must keep answering after the daemon died: {stdout}"
    );
}

/// `daemon stop --force` kills on purpose, so the kill is not an unexpected
/// exit. The daemon is SIGSTOPped first so it cannot drain on SIGTERM and the
/// SIGKILL escalation is really taken.
#[test]
fn a_forced_stop_leaves_no_warning() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    scratch.daemon("start").assert().success();
    let pid = scratch.daemon_pid().expect("the daemon wrote its pidfile");
    unsafe {
        libc::kill(pid, libc::SIGSTOP);
    }
    let output = scratch
        .daemon("stop")
        .arg("--force")
        .env("NESTWEAVER_STOP_GRACE_SECS", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("sending SIGKILL"),
        "the escalation must have been taken: {stderr}"
    );
    assert!(
        wait_until(Duration::from_secs(10), || unsafe { libc::kill(pid, 0) }
            != 0),
        "the forced stop must end daemon {pid}"
    );
    assert_eq!(
        scratch.unclean_exit_warning(),
        None,
        "a kill the operator asked for is not an unexpected exit"
    );
}

/// Ctrl-C on a foreground `daemon run` drains and returns like SIGTERM does,
/// instead of dying on the signal.
#[test]
fn sigint_on_a_foreground_daemon_is_a_clean_shutdown() {
    let scratch = CrashScratch::new();
    let _guard = scratch.guard();

    let mut command = StdCommand::new(bin_path());
    command
        .args(["daemon", "--db"])
        .arg(&scratch.db)
        .arg("run")
        .env_remove("NESTWEAVER_NO_DAEMON")
        .env_remove("NESTWEAVER_ALLOW_NO_DAEMON")
        .env_remove("NESTWEAVER_UPSTREAM")
        .env("HOME", &scratch.home)
        .env("XDG_CONFIG_HOME", scratch.home.join("config"))
        .env("XDG_CACHE_HOME", scratch.home.join("cache"))
        .env("XDG_DATA_HOME", scratch.home.join("data"))
        .env("XDG_STATE_HOME", scratch.home.join("state"))
        .env("XDG_RUNTIME_DIR", scratch.home.join("runtime"))
        .env("NESTWEAVER_SOCK_FALLBACK_DIR", scratch.home.join("sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("spawn foreground daemon");
    let pid = child.id() as i32;
    let ready = wait_until(Duration::from_secs(30), || {
        // An answered RPC, not just a pidfile: the signal handlers are
        // registered before the listener serves, and well after the pidfile.
        scratch.daemon_pid() == Some(pid)
            && scratch
                .cmd(&["brain", "status"])
                .output()
                .is_ok_and(|output| output.status.success())
    });
    assert_eq!(
        scratch.daemon_pid(),
        Some(pid),
        "the status probe must have reached this daemon, not started another"
    );
    if !ready {
        let _ = child.kill();
        panic!("the foreground daemon never became ready");
    }

    unsafe {
        libc::kill(pid, libc::SIGINT);
    }
    let mut status = None;
    let exited = wait_until(Duration::from_secs(30), || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    if !exited {
        let _ = child.kill();
        panic!("the daemon did not exit after SIGINT");
    }
    let status = status.unwrap();
    assert_eq!(
        status.code(),
        Some(0),
        "SIGINT must drain and return, not kill the process: {status:?}"
    );
    assert_eq!(scratch.unclean_exit_warning(), None);
}
