"""Pure fixture safety tests: temporary Git repositories and harmless children only."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

from isolated_daemon import (IsolatedDaemon, github_runner_context,
                             registered_shared_fixture_root, resolve_native_executable)


class FixtureSafetyTests(unittest.TestCase):
    def test_github_runner_context_matches_cargo_shim(self):
        complete = dict(GITHUB_ACTIONS="true", RUNNER_TEMP="/runner/temp",
                        RUNNER_OS="Linux", GITHUB_RUN_ID="123")
        cases = [
            ({}, False),
            ({"CI": "true"}, False),
            ({"GITHUB_ACTIONS": "true"}, False),
            ({"GITHUB_ACTIONS": "1", "RUNNER_TEMP": "t", "RUNNER_OS": "Linux",
              "GITHUB_RUN_ID": "1"}, False),
            (complete, True),
            (dict(complete, GITHUB_ACTIONS="1"), False),
        ]
        for environment, expected in cases:
            with self.subTest(environment=environment):
                self.assertEqual(github_runner_context(environment), expected)

    def make_fixture(self):
        fixture = IsolatedDaemon(sys.executable)
        self.addCleanup(shutil.rmtree, fixture.root)
        return fixture

    def test_git_environment_cannot_redirect_fixture_writes(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            external = root / "external"
            external.mkdir()
            clean = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
            clean.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
            subprocess.run(["git", "init", str(external)], env=clean,
                           check=True, capture_output=True)
            index = root / "external-index"
            index.write_bytes(b"must remain untouched")
            hooks = root / "hooks"
            hooks.mkdir()
            marker = root / "hook-ran"
            hook = hooks / "pre-commit"
            hook.write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 1\n")
            hook.chmod(0o755)
            config = root / "config"
            config.write_text(f"[core]\n hooksPath = {hooks}\n[commit]\n gpgSign = true\n")
            poison = dict(GIT_DIR=str(external / ".git"), GIT_WORK_TREE=str(external),
                          GIT_INDEX_FILE=str(index), GIT_CONFIG_GLOBAL=str(config),
                          GIT_CONFIG_SYSTEM=str(config), GIT_CONFIG_COUNT="1",
                          GIT_CONFIG_KEY_0="core.hooksPath", GIT_CONFIG_VALUE_0=str(hooks),
                          GIT_CONFIG_PARAMETERS="'commit.gpgSign=true'",
                          GIT_TEMPLATE_DIR=str(hooks), GIT_COMMON_DIR=str(external / ".git"))
            with patch.dict(os.environ, poison):
                fixture = self.make_fixture()
                fixture.create_repository()
            result = subprocess.run(["git", "log", "-1", "--format=%s"], cwd=fixture.repo,
                                    env=fixture.env, capture_output=True, text=True, check=True)
            self.assertEqual(result.stdout.strip(), "fixture")
            self.assertEqual(index.read_bytes(), b"must remain untouched")
            self.assertFalse(marker.exists())
            self.assertFalse(list((external / ".git" / "refs" / "heads").iterdir()))
            self.assertEqual(list(external.iterdir()), [external / ".git"])

    def test_launcher_and_wrapper_inputs_are_refused_before_any_filesystem_effect(self):
        with tempfile.TemporaryDirectory() as scratch:
            base = Path(scratch)
            node = base / "nestweaver"
            node.write_text("#!/usr/bin/env node\nconsole.log('launcher');\n")
            node.chmod(0o755)
            wrapper = base / "wrapper"
            wrapper.write_text("#!/bin/sh\nexec true\n")
            wrapper.chmod(0o755)
            link = base / "linked"
            link.symlink_to(node)
            with tempfile.TemporaryDirectory() as selected:
                for path in (node, wrapper, link):
                    with self.subTest(path=path.name), \
                            patch("isolated_daemon.subprocess.Popen") as popen, \
                            patch("isolated_daemon.tempfile.mkdtemp") as make:
                        with self.assertRaisesRegex(ValueError, "native"):
                            IsolatedDaemon(path, scratch_root=selected)
                        popen.assert_not_called()
                        make.assert_not_called()
                with patch("isolated_daemon.subprocess.Popen") as popen, \
                        patch("isolated_daemon.tempfile.mkdtemp") as make:
                    with self.assertRaisesRegex(ValueError, "npm launcher"):
                        IsolatedDaemon(node, scratch_root=selected)
                    popen.assert_not_called()
                    make.assert_not_called()
                self.assertEqual(list(Path(selected).iterdir()), [])

    def test_missing_and_non_executable_inputs_refuse(self):
        with tempfile.TemporaryDirectory() as scratch:
            base = Path(scratch)
            elf = base / "plain"
            elf.write_bytes(b"\x7fELF" + bytes(60))
            elf.chmod(0o644)
            with tempfile.TemporaryDirectory() as selected:
                for bad, errors in ((base / "absent", FileNotFoundError),
                                    (elf, (ValueError, PermissionError)),
                                    (base, (ValueError, PermissionError))):
                    with self.subTest(bad=bad.name), \
                            patch("isolated_daemon.tempfile.mkdtemp") as make:
                        with self.assertRaises(errors):
                            IsolatedDaemon(bad, scratch_root=selected)
                        make.assert_not_called()
                self.assertEqual(list(Path(selected).iterdir()), [])

    def test_fixture_daemon_uses_a_private_authority_registry(self):
        with patch.dict(os.environ, {"NESTWEAVER_AUTHORITY_DIR": "/elsewhere"}):
            fixture = self.make_fixture()
        authority = Path(fixture.env["NESTWEAVER_AUTHORITY_DIR"])
        self.assertEqual(authority.parent, fixture.root)
        self.assertTrue(authority.is_dir())
        self.assertEqual(authority.stat().st_mode & 0o777, 0o700)
        # The database sits under the child's temp dir, so debug builds
        # honour the override instead of using the account registry.
        self.assertTrue(fixture.db.is_relative_to(Path(fixture.env["TMPDIR"])))

    def test_native_executable_still_accepted(self):
        fixture = self.make_fixture()
        self.assertEqual(fixture.binary, Path(sys.executable).resolve())
        with tempfile.TemporaryDirectory() as scratch:
            for name, magic in (("elf", b"\x7fELF"), ("m32", b"\xfe\xed\xfa\xce"),
                                ("m64", b"\xfe\xed\xfa\xcf"), ("m32r", b"\xce\xfa\xed\xfe"),
                                ("m64r", b"\xcf\xfa\xed\xfe"), ("fat", b"\xca\xfe\xba\xbe")):
                path = Path(scratch) / name
                path.write_bytes(magic + bytes(12))
                path.chmod(0o755)
                with self.subTest(name=name):
                    self.assertEqual(resolve_native_executable(path), path.resolve())
            short = Path(scratch) / "short"
            short.write_bytes(b"\x7fE")
            short.chmod(0o755)
            with self.assertRaisesRegex(ValueError, "native"):
                resolve_native_executable(short)

    def test_scratch_root_kwarg_and_env_select_private_child(self):
        with tempfile.TemporaryDirectory(prefix="nw scratch ") as first, \
                tempfile.TemporaryDirectory(prefix="nw other ") as second:
            kwarg = IsolatedDaemon(sys.executable, scratch_root=first)
            self.addCleanup(shutil.rmtree, kwarg.root, True)
            self.assertEqual(kwarg.root.parent, Path(first).resolve())
            self.assertEqual(kwarg.root.stat().st_mode & 0o777, 0o700)
            self.assertEqual(kwarg.root.stat().st_uid, os.getuid())
            with patch.dict(os.environ, {"NW_FIXTURE_SCRATCH_ROOT": second}):
                from_env = IsolatedDaemon(sys.executable)
                self.addCleanup(shutil.rmtree, from_env.root, True)
                self.assertEqual(from_env.root.parent, Path(second).resolve())
                wins = IsolatedDaemon(sys.executable, scratch_root=first)
                self.addCleanup(shutil.rmtree, wins.root, True)
                self.assertEqual(wins.root.parent, Path(first).resolve())
        with patch.dict(os.environ):
            os.environ.pop("NW_FIXTURE_SCRATCH_ROOT", None)
            default = self.make_fixture()
            self.assertEqual(default.root.parent, Path("/tmp").resolve())

    def test_unusable_scratch_root_is_refused(self):
        with tempfile.TemporaryDirectory() as scratch:
            base = Path(scratch)
            plain = base / "file"
            plain.write_text("x")
            locked = base / "locked"
            locked.mkdir()
            locked.chmod(0o500)
            try:
                for bad in (base / "missing", plain, locked):
                    with self.subTest(bad=bad.name), \
                            patch("isolated_daemon.tempfile.mkdtemp") as make:
                        with self.assertRaises(ValueError):
                            IsolatedDaemon(sys.executable, scratch_root=bad)
                        make.assert_not_called()
            finally:
                locked.chmod(0o700)
            with self.subTest(bad="foreign"):
                if os.getuid() == 0:
                    self.skipTest("needs a non-root owner")
                foreign = base / "foreign"
                foreign.mkdir()
                foreign.chmod(0o1777)
                with patch("isolated_daemon.os.getuid",
                           return_value=foreign.stat().st_uid + 1), \
                        patch("isolated_daemon.tempfile.mkdtemp") as make:
                    with self.assertRaisesRegex(ValueError, "root-owned sticky"):
                        IsolatedDaemon(sys.executable, scratch_root=foreign)
                    make.assert_not_called()

    def test_long_base_uses_socket_fallback(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as scratch:
            prefix = Path(scratch).resolve()
            base = prefix / ("x" * (52 - len(os.fsencode(prefix)) - 1))
            base.mkdir()
            self.assertEqual(len(os.fsencode(base)), 52)
            fixture = IsolatedDaemon(sys.executable, scratch_root=base)
            self.addCleanup(shutil.rmtree, fixture.root, True)
            self.assertGreaterEqual(len(os.fsencode(fixture.runtime / "daemon.sock")), 104)
            self.assertEqual(fixture.socket_path.parent.parent, fixture.root / "sock")
            self.assertLess(len(os.fsencode(fixture.socket_path)), 104)
            self.assertTrue(IsolatedDaemon.is_temp_rooted(
                f"x --db {fixture.scratch}/a/b run", (fixture.scratch,)))
            self.assertFalse(IsolatedDaemon.is_temp_rooted("x --db /srv/prod/a run", (fixture.scratch,)))

    def test_temp_rooted_requires_an_exact_unambiguous_database_option(self):
        classify = IsolatedDaemon.is_temp_rooted
        self.assertTrue(classify("nestweaver daemon --db /var/tmp/fixture/db run", ("/var/tmp/fixture",)))
        self.assertTrue(classify("nestweaver daemon --db=/tmp/fixture/db run", ("/tmp/fixture",)))
        self.assertFalse(classify("nestweaver daemon --config /tmp/config --db /srv/prod/db run"))
        self.assertFalse(classify("nestweaver daemon --db /srv/prod/db --db /tmp/a run"))
        self.assertFalse(classify("nestweaver daemon --db relative run"))
        self.assertFalse(classify("nestweaver daemon --config /tmp/config run"))
        self.assertFalse(classify("nestweaver daemon --db '/tmp/unclosed run"))

    def test_exact_daemon_process_classification(self):
        classify = IsolatedDaemon.daemon_argv
        self.assertTrue(classify('/usr/bin/nestweaver', ['nestweaver', 'daemon', '--db', '/srv/x', 'run']))
        self.assertTrue(classify('/usr/bin/node', ['node', '/usr/bin/nestweaver', 'daemon', '--db=/srv/x', 'run']))
        self.assertTrue(classify('/usr/bin/nestweaver', ['nestweaver', 'daemon', 'start']))
        self.assertFalse(classify('/bin/bash', ['bash', '-c', 'nestweaver daemon run']))
        self.assertFalse(classify('/usr/bin/python', ['python', 'nestweaver', 'daemon', 'run']))
        self.assertFalse(classify('/usr/bin/nestweaver', ['nestweaver', 'daemon', 'status']))
        self.assertFalse(classify('/usr/bin/nestweaver', ['nestweaver', '--config', 'daemon', 'run']))
        self.assertFalse(IsolatedDaemon.is_temp_rooted('nestweaver daemon --db /tmp/not-registered run'))

    def test_deleted_executable_link_is_still_classified(self):
        # nw-847: /proc/<pid>/exe of a replaced or unlinked binary ends in " (deleted)".
        proc_executable = IsolatedDaemon.proc_executable
        self.assertEqual(proc_executable("/opt/nw/nestweaver (deleted)"), ("/opt/nw/nestweaver", True))
        self.assertEqual(proc_executable("/opt/nw/nestweaver"), ("/opt/nw/nestweaver", False))
        self.assertEqual(proc_executable("/opt/nw/nestweaver (deleted) (deleted)"),
                         ("/opt/nw/nestweaver (deleted)", True))
        self.assertTrue(IsolatedDaemon.daemon_argv(
            *proc_executable("/opt/nw/nestweaver (deleted)")[:1],
            ["nestweaver", "daemon", "--db", "/srv/x", "run"]))

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux /proc inventory")
    def test_live_deleted_executable_stays_in_inventory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            executable = root / "nestweaver"
            shutil.copy2("/bin/sh", executable)
            # The shell reads ./daemon as its script; no exec keeps the shell as the process.
            (root / "daemon").write_text("sleep 30\n:\n")
            child = subprocess.Popen([str(executable), "daemon", "run"], cwd=root,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, start_new_session=True)
            try:
                executable.unlink()
                self.assertTrue(os.readlink(f"/proc/{child.pid}/exe").endswith(" (deleted)"))
                found = IsolatedDaemon.daemons()
                self.assertIn(str(child.pid), found)
                self.assertEqual(found[str(child.pid)]["exe"], str(executable))
                self.assertTrue(found[str(child.pid)]["exe_deleted"])
            finally:
                # The child leads its own new session, so this group holds only it and its sleep.
                os.killpg(child.pid, signal.SIGTERM)
                child.wait(timeout=10)

    def test_inventory_detects_pid_reuse_by_birth(self):
        fixture = self.make_fixture()
        fixture.initial_daemons = {'42': {'exe':'/usr/bin/nestweaver', 'argv':['nestweaver','daemon','run','--db','/srv/prod'], 'birth':'100'}}
        after = {'42': dict(fixture.initial_daemons['42'], birth='101')}
        with patch.object(fixture, 'daemons', return_value=after):
            with self.assertRaisesRegex(AssertionError, 'identity changed'):
                fixture.close()

    def test_shared_fixture_root_requires_explicit_matching_private_bindings(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            root = Path(temp).resolve()
            bindings = {"NW_FIXTURE_SCRATCH_ROOT": str(root), "TMPDIR": str(root)}
            self.assertEqual(registered_shared_fixture_root(root, bindings)[0], root)
            self.assertIsNone(registered_shared_fixture_root(root, {"TMPDIR": str(root)}))
            self.assertIsNone(registered_shared_fixture_root(root, {"NW_FIXTURE_SCRATCH_ROOT": str(root)}))
            self.assertIsNone(registered_shared_fixture_root(root, dict(bindings, TMPDIR="/tmp")))
            self.assertIsNone(registered_shared_fixture_root(Path("/tmp"),
                {"NW_FIXTURE_SCRATCH_ROOT": "/tmp", "TMPDIR": "/tmp"}))
            with tempfile.TemporaryDirectory(dir=Path.home()) as elsewhere:
                self.assertIsNone(registered_shared_fixture_root(Path(elsewhere),
                    {"NW_FIXTURE_SCRATCH_ROOT": elsewhere, "TMPDIR": elsewhere}))
            root.chmod(0o750)
            try:
                self.assertIsNone(registered_shared_fixture_root(root, bindings))
            finally:
                root.chmod(0o700)

    def test_shared_private_root_exempts_sibling_only_while_still_private(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            root = Path(temp).resolve()
            with patch.dict(os.environ, {"NW_FIXTURE_SCRATCH_ROOT": str(root), "TMPDIR": str(root)}):
                fixture = IsolatedDaemon(sys.executable)
                sibling = {"exe": "/usr/bin/nestweaver", "birth": "42", "argv":
                           ["nestweaver", "daemon", "--db", str(root / "sibling/brain.lbug"), "run"]}
                outside = dict(sibling, argv=["nestweaver", "daemon", "--db", "/srv/user/brain.lbug", "run"])
                fixture.initial_daemons = {"42": sibling}
                with patch.object(fixture, "daemons", return_value={}):
                    fixture.close()
                self.assertTrue(next(e for e in fixture.events if e["kind"] == "production_daemon_check")["unchanged"])
                shutil.rmtree(fixture.root)
                fixture = IsolatedDaemon(sys.executable)
                fixture.initial_daemons = {"43": outside}
                with patch.object(fixture, "daemons", return_value={}):
                    with self.assertRaisesRegex(AssertionError, "identity changed"):
                        fixture.close()
                shutil.rmtree(fixture.root)
                fixture = IsolatedDaemon(sys.executable)
                fixture.initial_daemons = {"42": sibling}
                root.chmod(0o755)
                try:
                    with patch.object(fixture, "daemons", return_value={}):
                        with self.assertRaisesRegex(AssertionError, "identity changed"):
                            fixture.close()
                finally:
                    root.chmod(0o700)
                    shutil.rmtree(fixture.root)

    def test_overlong_scratch_root_is_refused(self):
        with tempfile.TemporaryDirectory() as scratch:
            base = Path(scratch) / ("long" * 25)
            base.mkdir()
            with self.assertRaisesRegex(ValueError, "too long"):
                IsolatedDaemon(sys.executable, scratch_root=base)
            self.assertEqual(list(base.iterdir()), [])

    def test_status_accepts_live_fixture(self):
        result = subprocess.CompletedProcess([], 0, json.dumps(dict(
            runtime_telemetry="available", indexing_active=False,
            repo_count=1, degraded_components=[])))
        IsolatedDaemon.assert_daemon_status(result)

    def test_status_rejects_direct_or_empty_response(self):
        for payload in [{}, {"runtime_telemetry": "unavailable"},
                        {"runtime_telemetry": "available", "indexing_active": False,
                         "repo_count": 1, "degraded_components": ["daemon_runtime"]}]:
            with self.subTest(payload=payload), self.assertRaises(AssertionError):
                IsolatedDaemon.assert_daemon_status(
                    subprocess.CompletedProcess([], 0, json.dumps(payload)))

    @staticmethod
    def status_result(*, stale=False, busy=False, repos=1, **updates):
        payload = dict(runtime_telemetry="available", indexing_active=False,
                       repo_count=repos, degraded_components=[],
                       status_observation=dict(stale=stale, busy=busy))
        payload.update(updates)
        return subprocess.CompletedProcess([], 0, json.dumps(payload))

    def test_indexed_status_waits_for_current_counts(self):
        fixture = self.make_fixture()
        fixture.run = Mock(side_effect=[self.status_result(stale=True, repos=0),
                                        self.status_result()])
        with patch("isolated_daemon.time.sleep"):
            result = fixture.wait_for_indexed_status()
        self.assertEqual(json.loads(result.stdout)["repo_count"], 1)
        self.assertEqual(fixture.run.call_count, 2)
        self.assertTrue(all(0 < call.kwargs["timeout"] <= 3
                            for call in fixture.run.call_args_list))

    def test_indexed_status_waits_for_expected_two_repositories(self):
        fixture = self.make_fixture()
        fixture.run = Mock(side_effect=[self.status_result(stale=True, repos=1),
                                        self.status_result(repos=2)])
        with patch("isolated_daemon.time.sleep"):
            result = fixture.wait_for_indexed_status(expected_repos=2)
        self.assertEqual(json.loads(result.stdout)["repo_count"], 2)
        self.assertEqual(fixture.run.call_count, 2)

    def test_indexed_status_rejects_current_wrong_expected_repository_count(self):
        fixture = self.make_fixture()
        fixture.run = Mock(return_value=self.status_result(repos=1))
        with patch("isolated_daemon.time.sleep") as sleep, self.assertRaises(AssertionError):
            fixture.wait_for_indexed_status(expected_repos=2)
        self.assertEqual(fixture.run.call_count, 1)
        sleep.assert_not_called()

    def test_indexed_status_wait_is_bounded_and_preserves_last_observation(self):
        fixture = self.make_fixture()
        fixture.run = Mock(return_value=self.status_result(stale=True, repos=0))
        fixture.record = Mock()
        clock = [0.0]
        def advance(seconds):
            clock[0] += seconds
        with patch("isolated_daemon.time.monotonic", side_effect=lambda: clock[0]), \
                patch("isolated_daemon.time.sleep", side_effect=advance):
            with self.assertRaisesRegex(TimeoutError, "did not become current"):
                fixture.wait_for_indexed_status(timeout=0.1)
        self.assertEqual(fixture.run.call_count, 1)
        self.assertEqual(fixture.record.call_args.kwargs["last_status"]["repo_count"], 0)

    def test_indexed_status_does_not_retry_invalid_or_direct_observations(self):
        for result in [self.status_result(repos=0),
                       self.status_result(stale=True, runtime_telemetry="unavailable"),
                       self.status_result(stale=True, degraded_components=["daemon_runtime"]),
                       self.status_result(status_observation=None),
                       self.status_result(status_observation=dict(stale="false", busy=False))]:
            with self.subTest(payload=result.stdout):
                fixture = self.make_fixture()
                fixture.run = Mock(return_value=result)
                with patch("isolated_daemon.time.sleep") as sleep, \
                        self.assertRaises(AssertionError):
                    fixture.wait_for_indexed_status()
                self.assertEqual(fixture.run.call_count, 1)
                sleep.assert_not_called()

    def signal_case(self, first_signal, group=False):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            helper = Path(__file__).resolve().parent
            driver = root / "driver.py"
            driver.write_text('''
import os, pathlib, signal, sys, time
sys.path.insert(0, sys.argv[1])
from isolated_daemon import IsolatedDaemon
out = pathlib.Path(sys.argv[2])
class DummyFixture(IsolatedDaemon):
    @staticmethod
    def daemons(): return {}
    def start(self):
        self.log = (self.root / "daemon.log").open("w")
        self.spawn_owned_child([sys.executable, "-c", """
import os, pathlib, signal, sys, time
out = pathlib.Path(sys.argv[1])
def drain(sig, frame):
    (out / 'draining').write_text(str(sig))
    time.sleep(0.4)
    (out / 'drained').write_text('yes')
    sys.exit(0)
def interrupted(sig, frame):
    (out / 'bad-sigint').write_text('unsafe')
    sys.exit(90)
signal.signal(signal.SIGTERM, drain)
signal.signal(signal.SIGINT, interrupted)
(out / 'child-ready.tmp').write_text(str(os.getpid()))
(out / 'child-ready.tmp').replace(out / 'child-ready')
while True: time.sleep(0.01)
""", str(out)])
        self.runtime.mkdir(parents=True)
        self.pidfile.write_text(str(self.child.pid))
        (out / "fixture-root").write_text(str(self.root))
        return self
fixture = DummyFixture(sys.executable)
with fixture:
    while not (out / "child-ready").exists(): time.sleep(0.01)
    (out / "ready").write_text(str(os.getpid()))
    while True: time.sleep(0.01)
''')
            process = subprocess.Popen([sys.executable, str(driver), str(helper), str(root)],
                                       start_new_session=True, stdin=subprocess.DEVNULL,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            def wait_file(name):
                deadline = time.monotonic() + 10
                while not (root / name).exists():
                    if process.poll() is not None or time.monotonic() >= deadline:
                        self.fail(f"driver not ready: {name}; exit={process.poll()}")
                    time.sleep(0.01)
            try:
                wait_file("ready")
                child_pid = int((root / "child-ready").read_text())
                self.assertEqual(os.getpgid(child_pid), child_pid)
                self.assertNotEqual(os.getpgid(child_pid), os.getpgid(process.pid))
                if group:
                    os.killpg(process.pid, first_signal)
                else:
                    process.send_signal(first_signal)
                wait_file("draining")
                # Interruption during the bounded drain must not interrupt cleanup.
                process.send_signal(signal.SIGINT)
                process.send_signal(signal.SIGTERM)
                stdout, stderr = process.communicate(timeout=10)
                self.assertEqual(process.returncode, 128 + first_signal, (stdout, stderr))
                self.assertEqual((root / "draining").read_text(), str(int(signal.SIGTERM)))
                self.assertTrue((root / "drained").exists())
                self.assertFalse((root / "bad-sigint").exists())
                with self.assertRaises(ProcessLookupError):
                    os.kill(child_pid, 0)
                fixture_root = Path((root / "fixture-root").read_text())
                evidence = [json.loads(line) for line in
                            (fixture_root / "evidence.jsonl").read_text().splitlines()]
                cleanup = [item for item in evidence if item["kind"] == "cleanup"]
                self.assertEqual(len(cleanup), 1)
                self.assertEqual(cleanup[0]["exit_code"], 0)
            finally:
                if process.poll() is None:
                    process.send_signal(signal.SIGTERM)
                    process.wait(timeout=10)
                if (root / "fixture-root").exists():
                    shutil.rmtree((root / "fixture-root").read_text())

    def test_ctrl_c_group_signal_drains_isolated_child(self):
        self.signal_case(signal.SIGINT, group=True)

    def test_parent_sigterm_drains_child(self):
        self.signal_case(signal.SIGTERM)

    def test_close_is_idempotent(self):
        fixture = self.make_fixture()
        fixture.initial_daemons = {}
        with patch.object(fixture, "daemons", return_value={}):
            fixture.close()
            fixture.close()
        checks = [event for event in fixture.events if event["kind"] == "production_daemon_check"]
        self.assertEqual(len(checks), 1)

    def cleanup_with_child(self, *, already_exited, exit_code):
        fixture = self.make_fixture()
        fixture.initial_daemons = {}
        child = Mock(pid=23456)
        child.returncode = exit_code if already_exited else None
        child.poll.return_value = child.returncode

        def finish_wait(timeout):
            self.assertEqual(timeout, 30)
            child.returncode = exit_code
            return exit_code

        child.wait.side_effect = finish_wait
        fixture.child = child
        return fixture, child

    def test_nonzero_exit_during_graceful_close_is_recorded_and_rejected(self):
        for exit_code in (7, -signal.SIGSEGV):
            with self.subTest(exit_code=exit_code):
                fixture, child = self.cleanup_with_child(already_exited=False,
                                                         exit_code=exit_code)
                with patch.object(fixture, "daemons", return_value={}):
                    with self.assertRaisesRegex(RuntimeError, f"exited with {exit_code}"):
                        fixture.close()
                child.send_signal.assert_called_once_with(signal.SIGTERM)
                child.wait.assert_called_once_with(timeout=30)
                cleanup = [event for event in fixture.events if event["kind"] == "cleanup"]
                self.assertEqual(len(cleanup), 1)
                self.assertEqual(cleanup[0]["exit_code"], exit_code)
                self.assertTrue(any(event["kind"] == "production_daemon_check"
                                    for event in fixture.events))

    def test_already_exited_nonzero_child_cannot_skip_failure_check(self):
        fixture, child = self.cleanup_with_child(already_exited=True, exit_code=9)
        with patch.object(fixture, "daemons", return_value={}):
            with self.assertRaisesRegex(RuntimeError, "exited with 9"):
                fixture.close()
        child.send_signal.assert_not_called()
        child.wait.assert_not_called()
        cleanup = [event for event in fixture.events if event["kind"] == "cleanup"]
        self.assertEqual(len(cleanup), 1)
        self.assertEqual(cleanup[0]["daemon_pid"], child.pid)
        self.assertEqual(cleanup[0]["exit_code"], 9)

    def test_clean_exit_remains_accepted_and_close_remains_idempotent(self):
        for already_exited in (False, True):
            with self.subTest(already_exited=already_exited):
                fixture, child = self.cleanup_with_child(already_exited=already_exited,
                                                         exit_code=0)
                with patch.object(fixture, "daemons", return_value={}):
                    fixture.close()
                    fixture.close()
                if already_exited:
                    child.send_signal.assert_not_called()
                    child.wait.assert_not_called()
                else:
                    child.send_signal.assert_called_once_with(signal.SIGTERM)
                    child.wait.assert_called_once_with(timeout=30)
                cleanup = [event for event in fixture.events if event["kind"] == "cleanup"]
                self.assertEqual(len(cleanup), 1)
                self.assertEqual(cleanup[0]["exit_code"], 0)

    def test_changed_pidfile_does_not_authorize_signaling_another_process(self):
        fixture, child = self.cleanup_with_child(already_exited=False, exit_code=0)
        fixture.runtime.mkdir(parents=True)
        fixture.pidfile.write_text(str(child.pid + 1))
        with self.assertRaisesRegex(RuntimeError, "ownership changed"):
            fixture.close()
        child.send_signal.assert_not_called()
        child.wait.assert_not_called()

    def test_drain_timeout_keeps_child_and_fixture_without_escalation(self):
        fixture, child = self.cleanup_with_child(already_exited=False, exit_code=0)
        child.wait.side_effect = subprocess.TimeoutExpired("owned-child", 30)
        with self.assertRaisesRegex(RuntimeError, "still draining"):
            fixture.close()
        child.send_signal.assert_called_once_with(signal.SIGTERM)
        child.kill.assert_not_called()
        self.assertIsNone(child.returncode)
        self.assertTrue(fixture.root.exists())
        cleanup = [event for event in fixture.events if event["kind"] == "cleanup"]
        self.assertEqual(len(cleanup), 1)
        self.assertIs(cleanup[0]["draining"], True)
        self.assertNotIn("exit_code", cleanup[0])


if __name__ == "__main__":
    unittest.main()
