#!/usr/bin/env python3
"""Daemon shutdown must not wait on client connections that never close.

Two scenarios, each against an isolated daemon the fixture owns:

  mcp-heartbeat  A `nestweaver mcp` proxy older than its heartbeat tick is
                 connected. `daemon stop` must still finish within seconds and
                 the proxy must stay alive or end cleanly. The proxy's heartbeat
                 connection used to be serviced only during each tick, so it
                 never answered the daemon's graceful close.
  silent-client  A raw client completes the HTTP/2 preface and then never reads.
                 The daemon must exit within its post-drain grace, leave no
                 pidfile or socket, and say in its log how many connections it
                 stopped waiting for.

  heartbeat-purpose  The heartbeat still does its job. Against a daemon that
                 exits after 5 idle seconds, an open MCP session that makes no
                 calls keeps the daemon alive; after the daemon is stopped and a
                 new one started, the same session's heartbeat reconnects and
                 keeps the new daemon alive too; and once the session is gone
                 the daemon does exit on its own (the control that shows the
                 idle timeout is live).

All rely on debug-only test hooks (a 200 ms heartbeat and a one second grace),
so they need the debug binary the test suite builds.
"""
import argparse
import json
import queue
import socket
import subprocess
import threading
import time

from isolated_daemon import IsolatedDaemon

STOP_LIMIT_SECONDS = 20
# The post-drain grace is one second here; allow generous scheduling slack.
STOP_EXPECTED_SECONDS = 15
HTTP2_PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + b"\x00\x00\x00\x04\x00\x00\x00\x00\x00"


def bounded_stop(fixture):
    """CLI `daemon stop`, failing (and killing the CLI) after STOP_LIMIT_SECONDS."""
    fixture.timeout = STOP_LIMIT_SECONDS
    started = time.monotonic()
    try:
        fixture.stop_owned_daemon()
    except subprocess.TimeoutExpired:
        raise AssertionError(
            f"daemon stop did not return within {STOP_LIMIT_SECONDS}s: "
            "the daemon is waiting on a client connection") from None
    return time.monotonic() - started


def start_proxy(fixture):
    env = dict(fixture.env, NESTWEAVER_TEST_MCP_HEARTBEAT_MS="200")
    proxy = subprocess.Popen(
        [str(fixture.binary), "mcp", "--db", str(fixture.db)], cwd=fixture.root, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    lines = queue.Queue()

    def pump():
        for line in proxy.stdout:
            lines.put(line)

    threading.Thread(target=pump, daemon=True).start()
    return proxy, lines


def mcp_heartbeat(fixture):
    proxy, lines = start_proxy(fixture)
    try:
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "t", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
             "params": {"name": "stale_check", "arguments": {}}},
        ]
        for request in requests:
            proxy.stdin.write(json.dumps(request) + "\n")
        proxy.stdin.flush()
        answered = set()
        while len(answered) < 2:
            try:
                reply = json.loads(lines.get(timeout=60))
            except queue.Empty:
                raise AssertionError("proxy did not answer initialize and the tool call") from None
            if isinstance(reply.get("id"), int):
                answered.add(reply["id"])
        # Several heartbeat ticks: the heartbeat connection is open by now.
        time.sleep(1.5)
        elapsed = bounded_stop(fixture)
        assert elapsed < STOP_EXPECTED_SECONDS, elapsed
        code = proxy.poll()
        assert code in (None, 0), f"proxy ended abnormally: {code}"
    finally:
        proxy.kill()
        proxy.wait()


class LogTail:
    """Collect the daemon's own log while it runs.

    The fixture database lives under the temp directory, and a clean shutdown of
    such a daemon deletes its log directory. The tail therefore keeps each log
    file open once it appears: an unlinked file stays readable through its open
    handle, so the last lines (written just before the deletion) are not lost.
    """

    def __init__(self, fixture):
        self.root = fixture.root
        self.handles = {}
        self.chunks = []
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def drain(self):
        for path in self.root.glob("state/**/daemon.log*"):
            if path not in self.handles:
                try:
                    self.handles[path] = path.open()
                except OSError:
                    continue
        for handle in self.handles.values():
            self.chunks.append(handle.read())

    def run(self):
        while not self.stop.is_set():
            self.drain()
            self.stop.wait(0.02)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        self.thread.join(timeout=5)
        for handle in self.handles.values():
            self.chunks.append(handle.read())
            handle.close()
        self.handles.clear()

    def text(self):
        return "".join(self.chunks)


def silent_client(fixture):
    silent = socket.socket(socket.AF_UNIX)
    tail = LogTail(fixture)
    try:
        tail.__enter__()
        silent.connect(str(fixture.socket_path))
        silent.sendall(HTTP2_PREFACE)
        # A round trip on a later connection proves the daemon accepted the
        # silent one first: connections are accepted in order.
        fixture.run("daemon", "--db", fixture.db, "status", "--json")
        elapsed = bounded_stop(fixture)
        assert elapsed < STOP_EXPECTED_SECONDS, elapsed
    finally:
        silent.close()
        tail.__exit__()
    assert not fixture.socket_path.exists(), "socket left behind"
    assert not fixture.pidfile.exists(), "pidfile left behind"
    log = tail.text()
    assert "stopped waiting for client connections to close" in log, log
    assert "open_connections=1" in log, log


def with_idle_timeout(fixture, seconds):
    """Make every daemon this fixture spawns exit after `seconds` idle."""
    original = fixture.spawn_owned_child
    fixture.spawn_owned_child = lambda command: original(
        [*command, "--idle-timeout", str(seconds)])


def initialize(proxy, lines):
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "t", "version": "1"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
    ]
    for request in requests:
        proxy.stdin.write(json.dumps(request) + "\n")
    proxy.stdin.flush()
    while True:
        try:
            reply = json.loads(lines.get(timeout=60))
        except queue.Empty:
            raise AssertionError("proxy did not answer initialize") from None
        if reply.get("id") == 1:
            return


def heartbeat_purpose(fixture):
    idle = 5
    proxy, lines = start_proxy(fixture)
    try:
        initialize(proxy, lines)
        # More than twice the idle timeout, with no tool calls: only the
        # heartbeat's pings count as activity.
        time.sleep(2 * idle + 2)
        assert fixture.child.poll() is None, "idle daemon exited under an open MCP session"

        # The heartbeat notices the stopped daemon and attaches to its successor.
        bounded_stop(fixture)
        assert proxy.poll() is None, "proxy exited when the daemon stopped"
        fixture.start()
        time.sleep(2 * idle + 2)
        assert fixture.child.poll() is None, \
            "restarted daemon was not kept alive by the session's heartbeat"
    finally:
        proxy.kill()
        proxy.wait()
    # Control: with the session gone nothing keeps the daemon alive.
    try:
        fixture.child.wait(timeout=4 * idle)
    except subprocess.TimeoutExpired:
        raise AssertionError("daemon did not idle out once the session ended") from None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--scenario", required=True, choices=["mcp-heartbeat", "silent-client", "heartbeat-purpose"])
    args = parser.parse_args()
    fixture = IsolatedDaemon(args.binary)
    fixture.env["NESTWEAVER_TEST_CONNECTION_GRACE_MS"] = "1000"
    if args.scenario == "heartbeat-purpose":
        with_idle_timeout(fixture, 5)
    with fixture:
        fixture.bootstrap()
        {"mcp-heartbeat": mcp_heartbeat, "silent-client": silent_client,
         "heartbeat-purpose": heartbeat_purpose}[args.scenario](fixture)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
