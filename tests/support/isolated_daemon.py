#!/usr/bin/env python3
"""Daemon-only release fixture. Never builds binaries or opens a graph store.

Run with --binary /absolute/path/to/nestweaver. --binary must be the native
ELF/Mach-O artifact, never the npm launcher: the launcher spawns the daemon as a
grandchild whose PID differs from the fixture-owned child. Artifacts remain under
a unique private nw-release-* directory, including on failure. That directory is
created inside the scratch base: --scratch-root, else the NW_FIXTURE_SCRATCH_ROOT
environment variable (not NESTWEAVER_-prefixed, which the fixture strips from the
child), else /tmp. The base must exist, be writable, and be owned by the current
user or be a root-owned sticky directory such as /tmp; all disk-capacity guards measure the filesystem that holds the
fixture root. Import IsolatedDaemon for additional CLI/MCP/HTTP acceptance
cases using the same isolated environment.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import shutil
import shlex
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time


def github_runner_context(environment=None):
    """Same predicate as scripts/ci-direct-cargo.sh. Env values cannot prove origin."""
    environment = os.environ if environment is None else environment
    return environment.get("GITHUB_ACTIONS") == "true" and all(
        environment.get(key) for key in ("RUNNER_TEMP", "RUNNER_OS", "GITHUB_RUN_ID")
    )


NATIVE_MAGIC = (b"\x7fELF", b"\xfe\xed\xfa\xce", b"\xfe\xed\xfa\xcf",
                b"\xce\xfa\xed\xfe", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe")
SCRATCH_ENV = "NW_FIXTURE_SCRATCH_ROOT"
DEFAULT_SCRATCH_ROOT = "/tmp"


def resolve_native_executable(path):
    """Resolve path and require a native ELF/Mach-O executable; no side effects."""
    resolved = Path(path).resolve(strict=True)
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise ValueError(f"{resolved} is not an executable regular file")
    with resolved.open("rb") as source:
        magic = source.read(4)
    if magic[:2] == b"#!":
        raise ValueError(
            f"{resolved} is a script, not the native artifact; an npm launcher spawns "
            "a child with a different PID than the fixture-owned process, so supply "
            "the native binary from the platform package")
    if magic not in NATIVE_MAGIC:
        raise ValueError(f"{resolved} is not a native ELF/Mach-O executable; "
                         "the fixture needs the native artifact")
    return resolved


def resolve_scratch_root(scratch_root=None):
    """Select and validate the scratch base: kwarg, then env var, then /tmp."""
    selected = scratch_root or os.environ.get(SCRATCH_ENV) or DEFAULT_SCRATCH_ROOT
    base = Path(selected)
    if not base.is_dir():
        raise ValueError(f"scratch root {selected} must be an existing directory")
    base = base.resolve()
    info = base.stat()
    # Accept our own directory, or a root-owned sticky one such as /tmp.
    if info.st_uid != os.getuid() and not (info.st_uid == 0 and info.st_mode & stat.S_ISVTX):
        raise ValueError(f"scratch root {base} must be owned by the current user "
                         "or be a root-owned sticky directory such as /tmp")
    if not (info.st_mode & 0o300 == 0o300 and os.access(base, os.W_OK | os.X_OK)):
        raise ValueError(f"scratch root {base} must be writable")
    return base


def registered_shared_fixture_root(scratch, environment=None):
    """Only a deliberately shared, private TMPDIR may exempt sibling fixtures."""
    environment = os.environ if environment is None else environment
    configured = environment.get(SCRATCH_ENV)
    tmpdir = environment.get("TMPDIR")
    if not configured or not tmpdir:
        return None
    try:
        root = Path(configured).resolve(strict=True)
        if root != Path(tmpdir).resolve(strict=True) or root != Path(scratch).resolve(strict=True):
            return None
        system_tmp = Path("/tmp").resolve(strict=True)
        if root == system_tmp or not root.is_relative_to(system_tmp):
            return None
        info = root.stat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            return None
        return root, (info.st_dev, info.st_ino)
    except (OSError, RuntimeError, ValueError):
        return None


class IsolatedDaemon:
    def __init__(self, binary, timeout=120, scratch_root=None):
        # Validate everything before the first filesystem effect.
        self.binary = resolve_native_executable(binary)
        self.scratch = resolve_scratch_root(scratch_root)
        self.shared_fixture_root = registered_shared_fixture_root(self.scratch)
        self.timeout = timeout
        self.root = Path(tempfile.mkdtemp(prefix="nw-release-", dir=self.scratch)).resolve()
        self.db = self.root / "fixture.lbug"
        self.daemon_config = None
        self.repo = self.root / "repo"
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("NESTWEAVER_", "GIT_"))}
        for name, folder in [("HOME", "home"), ("XDG_CONFIG_HOME", "config"),
                             ("XDG_CACHE_HOME", "cache"), ("XDG_DATA_HOME", "data"),
                             ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "run")]:
            path = self.root / folder
            path.mkdir(mode=0o700)
            self.env[name] = str(path)
        self.env["NESTWEAVER_SOCK_FALLBACK_DIR"] = str(self.root / "sock")
        self.env["NESTWEAVER_DIAGNOSTIC_WIDTH"] = "1000"
        # The authority registry is resolved from the account, not from HOME,
        # so a private HOME alone would let the fixture daemon record itself
        # in the developer's live registry. Debug builds honour this override
        # for databases under the temp dir, which the default scratch root is.
        authority = self.root / "authority"
        authority.mkdir(mode=0o700)
        self.env["NESTWEAVER_AUTHORITY_DIR"] = str(authority)
        # Git must not inherit repository/index/config routing from hooks or
        # shell wrappers. Its system/global configuration is disabled too.
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_SYSTEM=os.devnull,
                        GIT_CONFIG_GLOBAL=os.devnull)
        self.git_empty = self.root / "git-empty"
        self.git_empty.mkdir()
        self.child = None
        self._old_handlers = {}
        self._interrupted = None
        self._spawning = False
        self._closing = False
        self._closed = False
        self.log = None
        self.events = []
        self.instance = hashlib.sha256(os.fsencode(self.db)).hexdigest()[:8]
        self.runtime = self.root / "run" / "nestweaver" / self.instance
        self.pidfile = self.runtime / "daemon.pid"
        self.socket_path = self.runtime / "daemon.sock"
        if len(os.fsencode(self.socket_path)) >= 104:
            self.socket_path = self.root / "sock" / self.instance / "daemon.sock"
        if len(os.fsencode(self.socket_path)) >= 104:
            shutil.rmtree(self.root, ignore_errors=True)
            raise ValueError(f"scratch root {self.scratch} is too long for a Unix socket "
                             "path; choose a base of at most 58 bytes")
        self.initial_daemons = self.daemons()
        self.record(kind="fixture", db=str(self.db), root=str(self.root),
                    binary=str(self.binary), binary_sha256=self.binary_digest(),
                    existing_daemons=self.initial_daemons,
                    source_revision=self.source_revision())

    def source_revision(self):
        result = subprocess.run(["git", "rev-parse", "HEAD"],
                                cwd=Path(__file__).resolve().parents[2], env=self.env,
                                capture_output=True, text=True, timeout=10)
        return result.stdout.strip() if result.returncode == 0 else None

    def binary_digest(self):
        digest = hashlib.sha256()
        with self.binary.open("rb") as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(chunk)
        return digest.hexdigest()

    @staticmethod
    def daemon_argv(executable, argv):
        """Classify native or Node launcher daemon roles from exact argv tokens."""
        if not argv:
            return False
        exe = Path(executable).name
        if exe in ("node", "nodejs"):
            if len(argv) < 2 or Path(argv[1]).name not in ("nestweaver", "nestweaver.js"):
                return False
            args = argv[2:]
        elif exe == "nestweaver" or exe.startswith("nestweaver-"):
            args = argv[1:]
        else:
            return False
        # Option values cannot double as commands.
        positional = []
        i = 0
        options_with_value = {"--db", "--config", "--instance", "--socket", "--idle-timeout"}
        while i < len(args):
            arg = args[i]
            if arg in options_with_value:
                i += 2
                continue
            if arg.startswith("-"):
                i += 1
                continue
            positional.append(arg)
            i += 1
        return len(positional) >= 2 and positional[:2] in (["daemon", "run"], ["daemon", "start"])

    @staticmethod
    def proc_executable(link):
        """Split a Linux /proc/<pid>/exe link into (path, deleted).

        A process whose binary was replaced or unlinked (npm update, cargo
        relink) reports "<path> (deleted)". Strip exactly one suffix so the
        daemon stays in the inventory (nw-847)."""
        suffix = " (deleted)"
        if link.endswith(suffix):
            return link[:-len(suffix)], True
        return link, False

    @staticmethod
    def daemons():
        if sys.platform.startswith("linux"):
            found = {}
            for entry in Path("/proc").iterdir():
                if not entry.name.isdecimal():
                    continue
                argv = []
                try:
                    # stat comm is parenthesized and can itself contain spaces and ')'.
                    stat_fields = (entry / "stat").read_text().rsplit(")", 1)[1].split()
                    birth = stat_fields[19]  # field 22, after pid and comm
                    raw = (entry / "cmdline").read_bytes()
                    argv = [os.fsdecode(x) for x in raw.split(b"\0") if x]
                    executable, exe_deleted = IsolatedDaemon.proc_executable(
                        os.readlink(entry / "exe"))
                    again = (entry / "stat").read_text().rsplit(")", 1)[1].split()[19]
                    if birth != again:
                        raise RuntimeError(f"process {entry.name} changed during inventory")
                except (OSError, IndexError):
                    # A process may exit during enumeration. If argv identifies a
                    # candidate but metadata is unavailable while it still exists,
                    # fail closed instead of silently forgetting a protected daemon.
                    if entry.exists() and 'argv' in locals() and argv and IsolatedDaemon.daemon_argv(argv[0], argv):
                        raise RuntimeError(f"cannot identify daemon process {entry.name}")
                    continue
                if IsolatedDaemon.daemon_argv(executable, argv):
                    found[entry.name] = {"exe": executable, "argv": argv, "birth": birth,
                                         "exe_deleted": exe_deleted}
            return found
        # macOS remains the existing conservative ps provider until qualified.
        result = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True,
                                text=True, check=True, timeout=10)
        return {parts[0]: parts[1] for line in result.stdout.splitlines()
                if len(parts := line.strip().split(maxsplit=1)) == 2
                and "nestweaver" in parts[1] and "daemon" in parts[1]
                and " run" in parts[1]}

    @staticmethod
    def is_temp_rooted(command, extra_roots=()):
        """True when a daemon command line serves a database under a temp dir
        or a selected fixture scratch base (extra_roots)."""
        try:
            argv = command.get("argv", []) if isinstance(command, dict) else shlex.split(command)
        except ValueError:
            return False
        databases = []
        for index, arg in enumerate(argv):
            if arg == "--db" and index + 1 < len(argv):
                databases.append(argv[index + 1])
            elif arg.startswith("--db="):
                databases.append(arg[len("--db="):])
        # Ambiguous, missing or relative database options never exempt a process.
        if len(databases) != 1 or not Path(databases[0]).is_absolute():
            return False
        try:
            database = Path(databases[0]).resolve()
            roots = {Path(root).resolve() for root in extra_roots}
            return any(database != root and database.is_relative_to(root) for root in roots)
        except (OSError, RuntimeError, ValueError):
            return False

    def record(self, **event):
        event["time"] = time.time()
        self.events.append(event)
        with (self.root / "evidence.jsonl").open("a") as output:
            output.write(json.dumps(event) + "\n")

    def run(self, *args, expected=0, timeout=None):
        command = [str(self.binary), *map(str, args)]
        started = time.monotonic()
        try:
            result = subprocess.run(command, cwd=self.root, env=self.env,
                                    capture_output=True, text=True,
                                    timeout=timeout or self.timeout)
        except subprocess.TimeoutExpired as error:
            self.record(kind="cli_timeout", request=command,
                        stdout=str(error.stdout or ""), stderr=str(error.stderr or ""),
                        elapsed_seconds=time.monotonic() - started,
                        daemon_pid=self.child.pid if self.child else None)
            raise
        self.record(kind="cli", request=command, stdout=result.stdout,
                    stderr=result.stderr, exit_code=result.returncode,
                    elapsed_seconds=time.monotonic() - started,
                    daemon_pid=self.child.pid if self.child else None)
        if result.returncode != expected:
            raise RuntimeError(f"{command}: exit {result.returncode}\n{result.stderr}")
        return result

    def stop_owned_daemon(self):
        """Exercise CLI stop while this parent reaps only its own daemon.

        The stop CLI waits for the daemon PID to disappear. An exited direct
        child keeps that PID as a zombie until this fixture reaps it, so waiting
        for the CLI before calling Popen.wait would deadlock the acceptance test.
        The reaper never sends signals and is cancelled before normal cleanup
        on a failed stop request.
        """
        child = self.child
        if child is None or child.poll() is not None:
            raise AssertionError("CLI stop requires the live fixture-owned daemon")
        owned_pid = child.pid
        if int(self.pidfile.read_text().strip()) != owned_pid:
            raise AssertionError("refusing CLI stop after fixture PID ownership changed")
        cancelled = threading.Event()
        reaper_errors = []

        def reap_owned_child():
            try:
                while not cancelled.is_set():
                    try:
                        child.wait(timeout=0.1)
                        return
                    except subprocess.TimeoutExpired:
                        pass
            except BaseException as error:
                reaper_errors.append(error)

        reaper = threading.Thread(target=reap_owned_child,
                                  name=f"fixture-reaper-{owned_pid}", daemon=True)
        reaper.start()
        try:
            result = self.run("daemon", "--db", self.db, "stop")
            reaper.join(timeout=30)
        finally:
            cancelled.set()
            reaper.join(timeout=2)
            self.record(kind="owned_daemon_stop", daemon_pid=owned_pid,
                        exit_code=child.returncode, reaper_finished=not reaper.is_alive(),
                        reaper_errors=[str(error) for error in reaper_errors])
            if reaper.is_alive():
                raise RuntimeError("fixture-owned reaper did not stop")
        if reaper_errors:
            raise RuntimeError("fixture-owned reaper failed") from reaper_errors[0]
        if self.child is not child or child.pid != owned_pid or child.returncode != 0:
            raise AssertionError(
                f"CLI stop did not drain the same owned daemon {owned_pid}: {child.returncode}")
        return result

    def _handle_signal(self, signum, _frame):
        if self._interrupted is None:
            self._interrupted = signum
        # Never interrupt child-handle publication or a drain already underway.
        # Further signals cannot turn graceful cleanup into an abrupt exit.
        if not self._spawning and not self._closing:
            raise SystemExit(128 + self._interrupted)

    def install_signal_handlers(self):
        for signum in (signal.SIGINT, signal.SIGTERM):
            self._old_handlers[signum] = signal.signal(signum, self._handle_signal)

    def spawn_owned_child(self, command):
        self._spawning = True
        try:
            self.child = subprocess.Popen(
                command, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                stdout=self.log, stderr=subprocess.STDOUT, start_new_session=True)
        finally:
            self._spawning = False
        if self._interrupted is not None:
            raise SystemExit(128 + self._interrupted)

    def start(self):
        self.run("--version")
        self.log = (self.root / "daemon.log").open("w")
        command = [str(self.binary), "daemon", "--db", str(self.db), "run"]
        if self.daemon_config is not None:
            command.extend(["--config", str(self.daemon_config)])
        self.spawn_owned_child(command)
        self.record(kind="daemon_start", request=command, daemon_pid=self.child.pid)
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            if self.child.poll() is not None:
                raise RuntimeError(f"daemon exited; inspect {self.root / 'daemon.log'}")
            try:
                with socket.socket(socket.AF_UNIX) as probe:
                    probe.settimeout(0.25)
                    probe.connect(str(self.socket_path))
                if int(self.pidfile.read_text().strip()) != self.child.pid:
                    raise RuntimeError("fixture pidfile does not identify the owned child")
                self.run("daemon", "--db", self.db, "status", "--json")
                return self
            except (FileNotFoundError, ConnectionRefusedError, socket.timeout):
                time.sleep(0.1)
        self.record(kind="readiness_timeout", daemon_pid=self.child.pid,
                    socket=str(self.socket_path), timeout_seconds=self.timeout)
        raise TimeoutError(f"daemon readiness timed out; artifacts: {self.root}")

    def create_repository(self):
        self.repo.mkdir()
        (self.repo / "main.js").write_text(
            "export function releaseTarget(name) { return name; }\n"
            "export function releaseCaller() { return releaseTarget('release'); }\n")
        for args in [("init", "--template", str(self.git_empty)), ("add", "."),
                     ("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                      "commit", "-m", "fixture")]:
            subprocess.run(["git", "-c", f"core.hooksPath={self.git_empty}",
                            "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false", *args],
                           cwd=self.repo, env=self.env, stdin=subprocess.DEVNULL,
                           capture_output=True, check=True, timeout=30)

    @staticmethod
    def assert_daemon_status(result, *, indexed=True, expected_repos=1):
        payload = json.loads(result.stdout)
        if (payload.get("runtime_telemetry") != "available"
                or not isinstance(payload.get("indexing_active"), bool)
                or (indexed and payload.get("repo_count") != expected_repos)
                or "daemon_runtime" in payload.get("degraded_components", [])):
            raise AssertionError(f"expected indexed fixture and live daemon telemetry: {payload}")

    def wait_for_indexed_status(self, timeout=25, *, expected_repos=1):
        deadline = time.monotonic() + min(timeout, self.timeout)
        last = None
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                self.record(kind="indexed_status_timeout", last_status=last)
                raise TimeoutError(f"indexed status did not become current: {last}")
            result = self.run("brain", "status", "--db", self.db, "--json",
                              timeout=min(3, remaining))
            self.assert_daemon_status(result, indexed=False)
            last = json.loads(result.stdout)
            observation = last.get("status_observation")
            if (not isinstance(observation, dict)
                    or not isinstance(observation.get("stale"), bool)
                    or not isinstance(observation.get("busy"), bool)):
                raise AssertionError(f"expected explicit daemon observation: {last}")
            if not observation["stale"] and not observation["busy"]:
                self.assert_daemon_status(result, expected_repos=expected_repos)
                self.record(kind="indexed_status_current", observation=observation)
                return result
            time.sleep(min(0.1, remaining))

    def bootstrap(self):
        self.create_repository()
        self.run("index", "--repo", self.repo, "--db", self.db)
        self.wait_for_indexed_status()
        result = self.run("impact", "releaseTarget", "--db", self.db, "--json")
        payload = json.loads(result.stdout)
        if payload.get("status") in ("not_found", "ambiguous", "error"):
            raise AssertionError(f"fixture symbol was not resolved: {payload}")
        if "releaseCaller" not in result.stdout:
            raise AssertionError("daemon impact response omitted the fixture caller")
        if int(self.pidfile.read_text().strip()) != self.child.pid:
            raise AssertionError("CLI replaced the fixture daemon")
        self.record(kind="release_daemon_fixture_bootstrap", passed=True,
                    daemon_pid=self.child.pid)

    def check_standard_artifact_policy_in_ci(self):
        if not github_runner_context():
            raise RuntimeError("actual bypass rejection probes are CI-only")
        version = self.run("--version").stdout
        if "+release-fixture-hooks" in version:
            raise AssertionError("fixture-hook artifact must never be distributed")
        original = self.env.copy()
        try:
            for flag in (False, True):
                for request_env in (False, True):
                    for permit in (False, True):
                        if not flag and not request_env:
                            continue
                        self.env = original.copy()
                        if request_env:
                            self.env["NESTWEAVER_NO_DAEMON"] = "1"
                        if permit:
                            self.env["NESTWEAVER_ALLOW_NO_DAEMON"] = "1"
                        args = ["brain", "status", "--db", self.db, "--json"]
                        if flag:
                            args.append("--no-daemon")
                        result = self.run(*args)
                        self.assert_daemon_status(result)
                        if "Routing through the daemon" not in result.stderr:
                            raise AssertionError("standard artifact did not disclose bypass refusal")
                        if int(self.pidfile.read_text().strip()) != self.child.pid:
                            raise AssertionError("rejection probe replaced fixture daemon")
            self.record(kind="release_standard_artifact_cannot_bypass", passed=True)
        finally:
            self.env = original

    def close(self):
        if self._closed or self._closing:
            return
        self._closing = True
        try:
            if self._interrupted is not None:
                self.record(kind="interruption", signal=self._interrupted)
            self._close_owned_child()
        finally:
            self._closed = True
            if self.log:
                self.log.close()
            for signum, previous in self._old_handlers.items():
                signal.signal(signum, previous)
            self._old_handlers.clear()
        if self._interrupted is not None:
            raise SystemExit(128 + self._interrupted)

    def _close_owned_child(self):
        if self.child and self.child.poll() is None:
            # This unreaped child cannot have its PID recycled. We launched it
            # directly with this exact DB, never via launchd/autostart. A changed
            # pidfile refuses cleanup; it never authorizes another signal target.
            if self.pidfile.exists() and int(self.pidfile.read_text().strip()) != self.child.pid:
                raise RuntimeError(f"ownership changed; fixture preserved at {self.root}")
            self.child.send_signal(signal.SIGTERM)
            try:
                self.child.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.record(kind="cleanup", draining=True, daemon_pid=self.child.pid)
                raise RuntimeError(f"owned daemon still draining; preserved {self.root}")
        if self.child is not None:
            self.record(kind="cleanup", daemon_pid=self.child.pid,
                        exit_code=self.child.returncode)
        if self.log:
            self.log.close()
        after = self.daemons()
        # The current fixture is always known. A sibling root counts only if
        # both explicit env bindings still identify the same private inode.
        roots = [self.root]
        if (self.shared_fixture_root is not None
                and registered_shared_fixture_root(self.scratch) == self.shared_fixture_root):
            roots.append(self.shared_fixture_root[0])
        changed = {pid: command for pid, command in self.initial_daemons.items()
                   if after.get(pid) != command
                   and not self.is_temp_rooted(command, roots)}
        self.record(kind="production_daemon_check", unchanged=not changed, changed=changed)
        if changed:
            raise AssertionError(f"pre-existing daemon identity changed: {changed}")
        if self.child is not None and self.child.returncode != 0:
            raise RuntimeError(
                f"owned daemon exited with {self.child.returncode}; preserved {self.root}")

    def __enter__(self):
        self.install_signal_handlers()
        try:
            return self.start()
        except BaseException:
            self.close()
            raise

    def __exit__(self, *_):
        self.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--ci-policy-test", action="store_true", help="CI-only standard artifact rejection probes")
    parser.add_argument("--scratch-root", help=f"Fixture scratch base (default ${SCRATCH_ENV} or /tmp)")
    args = parser.parse_args()
    fixture = IsolatedDaemon(args.binary, scratch_root=args.scratch_root)
    print(f"Release fixture artifacts: {fixture.root}", flush=True)
    with fixture:
        fixture.bootstrap()
        if args.ci_policy_test:
            fixture.check_standard_artifact_policy_in_ci()
    print("release_daemon_fixture_bootstrap: PASS", flush=True)


if __name__ == "__main__":
    main()
