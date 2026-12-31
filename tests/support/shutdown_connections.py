#!/usr/bin/env python3
"""Daemon shutdown must not wait on client connections that never close.

Each scenario runs against an isolated daemon the fixture owns:

  mcp-heartbeat  A `nestweaver mcp` proxy older than its heartbeat tick is
                 connected. `daemon stop` must still finish within seconds and
                 the proxy must stay alive or end cleanly. The proxy's heartbeat
                 connection used to be serviced only during each tick, so it
                 never answered the daemon's graceful close. The daemon's
                 connection grace is a long 60 s here, and the daemon log must
                 not say it stopped waiting: the heartbeat connection has to
                 close on its own, or the daemon's bound would hide the defect.
  silent-client  A raw client completes the HTTP/2 preface and then never reads.
                 The daemon must exit within its post-drain grace, leave no
                 pidfile or socket, and say in its log how many connections it
                 stopped waiting for.
  silent-network-client
                 The same bound through an ephemeral loopback TCP gRPC
                 listener. Observe its HTTP/2 SETTINGS before requesting stop,
                 and identify the network drain branch in the daemon log.
  closing-network-client
                 A TCP peer that completes the same handshake and disconnects
                 promptly. Shutdown must not rely on the long grace timer.
  silent-client-second-signal
                 The same client, with a 60 s grace. After the drain a second
                 SIGTERM ends the wait at once and the daemon exits promptly.

  heartbeat-purpose  The heartbeat still does its job. Against a daemon that
                 exits after 10 idle seconds, an open MCP session that makes no
                 calls keeps the daemon alive; after the daemon is stopped and a
                 new one started, the same session's heartbeat reconnects and
                 keeps the new daemon alive too; and once the session is gone
                 the daemon does exit on its own (the control that shows the
                 idle timeout is live).

All rely on debug-only test hooks (a 200 ms heartbeat and a connection grace
of one second, or 60 s where the scenario says so), so they need the debug
binary the test suite builds.
"""
import argparse
import json
import queue
import signal
import socket
import subprocess
import threading
import time

from isolated_daemon import IsolatedDaemon

STOP_LIMIT_SECONDS = 20
# The post-drain grace is one second here; allow generous scheduling slack.
STOP_EXPECTED_SECONDS = 15
# With a 60 s grace a stop that needs no bound is quick; a stop that ends only
# because the bound cut a connection takes the whole grace.
QUICK_STOP_SECONDS = 8
LONG_GRACE_MS = "60000"
# Matches the daemon's own words when it gives up on client connections.
GAVE_UP_ON_CLIENTS = "stopped waiting for client connections to close"
HTTP2_PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + b"\x00\x00\x00\x04\x00\x00\x00\x00\x00"


def bounded_stop(fixture):
    """CLI `daemon stop`, failing (and killing the CLI) after STOP_LIMIT_SECONDS."""
    # The bound applies to this one call only; later steps keep the fixture's
    # own, longer timeout.
    saved_timeout = fixture.timeout
    fixture.timeout = STOP_LIMIT_SECONDS
    started = time.monotonic()
    try:
        fixture.stop_owned_daemon()
    except subprocess.TimeoutExpired:
        raise AssertionError(
            f"daemon stop did not return within {STOP_LIMIT_SECONDS}s: "
            "the daemon is waiting on a client connection") from None
    finally:
        fixture.timeout = saved_timeout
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
    tail = LogTail(fixture)
    tail.__enter__()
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
        code = proxy.poll()
    finally:
        proxy.kill()
        proxy.wait()
        tail.__exit__()
    # The grace is 60 s: only the heartbeat closing its own connection (not the
    # daemon cutting it) lets the stop finish quickly and the log stay quiet.
    assert elapsed < QUICK_STOP_SECONDS, elapsed
    assert code in (None, 0), f"proxy ended abnormally: {code}"
    log = tail.text()
    assert "daemon shutting down, cleaning up" in log, log
    assert GAVE_UP_ON_CLIENTS not in log, \
        f"the daemon had to cut a connection; the heartbeat did not close it:\n{log}"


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
    assert GAVE_UP_ON_CLIENTS in log, log
    assert "open_connections=" in log, log
    count = int(log.split("open_connections=")[1].split()[0])
    assert count >= 1, log



class NetworkDaemon(IsolatedDaemon):
    def spawn_owned_child(self, command):
        self.port_file = self.root / "ports"
        super().spawn_owned_child([
            *command, "--server", "--bind", "127.0.0.1:0",
            "--port-file", str(self.port_file),
        ])

    def start(self):
        super().start()
        ports = [int(p) for p in self.port_file.read_text().splitlines()]
        assert len(ports) == 2 and all(0 < port < 65536 for port in ports), ports
        self.grpc_port, self.mcp_port = ports
        assert self.grpc_port != self.mcp_port, ports
        return self


def read_exact(peer, size):
    data = bytearray()
    while len(data) < size:
        chunk = peer.recv(size - len(data))
        assert chunk, "TCP gRPC closed before sending its settings"
        data.extend(chunk)
    return data


def network_client(fixture, hold_until_stop):
    address = ("127.0.0.1", fixture.grpc_port)
    with LogTail(fixture) as tail:
        with socket.create_connection(address, timeout=5) as peer:
            peer.sendall(HTTP2_PREFACE)
            header = read_exact(peer, 9)
            size = int.from_bytes(header[:3], "big")
            assert header[3:] == b"\x04\x00\x00\x00\x00\x00" and size <= 16384, header
            read_exact(peer, size)
            fixture.record(kind="accepted_tcp_grpc_peer", port=fixture.grpc_port,
                           daemon_pid=fixture.child.pid, held=hold_until_stop)
            if hold_until_stop:
                # Leave the established peer connected and silent while
                # shutdown awaits its network task.
                elapsed = bounded_stop(fixture)
        if not hold_until_stop:
            elapsed = bounded_stop(fixture)

    log = tail.text()
    network_lines = [line for line in log.splitlines() if "TCP gRPC" in line]
    assert any("draining public network server" in line for line in network_lines), log
    gave_up = any(GAVE_UP_ON_CLIENTS in line for line in network_lines)
    assert gave_up == hold_until_stop, log
    assert elapsed < (STOP_EXPECTED_SECONDS if hold_until_stop else QUICK_STOP_SECONDS), elapsed
    assert fixture.child.returncode == 0
    assert not fixture.socket_path.exists() and not fixture.pidfile.exists()
    status = fixture.run("daemon", "--db", fixture.db, "status", "--json")
    assert json.loads(status.stdout)["state"] == "not_running", status.stdout
    for port in [fixture.grpc_port, fixture.mcp_port]:
        with socket.socket() as closed:
            closed.settimeout(1)
            assert closed.connect_ex(("127.0.0.1", port)) != 0, port
    fixture.record(kind="network_shutdown", elapsed_seconds=elapsed,
                   waited_for_bound=gave_up, daemon_pid=fixture.child.pid)

def accepting(fixture):
    try:
        with socket.socket(socket.AF_UNIX) as probe:
            probe.settimeout(0.5)
            probe.connect(str(fixture.socket_path))
        return True
    except (FileNotFoundError, ConnectionRefusedError, socket.timeout):
        return False


def silent_client_second_signal(fixture):
    """With a long grace a second SIGTERM after the drain ends the wait."""
    silent = socket.socket(socket.AF_UNIX)
    tail = LogTail(fixture)
    code = None
    elapsed = None
    try:
        tail.__enter__()
        silent.connect(str(fixture.socket_path))
        silent.sendall(HTTP2_PREFACE)
        fixture.run("daemon", "--db", fixture.db, "status", "--json")
        fixture.child.send_signal(signal.SIGTERM)
        # The drain is quick on an idle daemon: the socket stops accepting.
        deadline = time.monotonic() + 30
        while accepting(fixture):
            assert time.monotonic() < deadline, "the socket never stopped accepting"
            time.sleep(0.1)
        # The silent client holds the daemon; the 60 s bound has not been reached.
        time.sleep(1.0)
        assert fixture.child.poll() is None, "the daemon exited before the second signal"
        started = time.monotonic()
        fixture.child.send_signal(signal.SIGTERM)
        try:
            code = fixture.child.wait(timeout=STOP_EXPECTED_SECONDS)
        except subprocess.TimeoutExpired:
            raise AssertionError(
                "a second SIGTERM after the drain did not end the wait for connections") from None
        elapsed = time.monotonic() - started
    finally:
        silent.close()
        tail.__exit__()
    assert elapsed < QUICK_STOP_SECONDS, elapsed
    assert code == 0, f"daemon exit status {code}"
    log = tail.text()
    # The second signal ends the wait through the same path as the bound.
    assert "shutdown drain already complete" in log, log
    assert not fixture.socket_path.exists(), "socket left behind"
    assert not fixture.pidfile.exists(), "pidfile left behind"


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


# Long enough that a slow runner's proxy start-up does not idle the daemon out
# before the first heartbeat; short against the 200 ms heartbeat.
IDLE_SECONDS = 10


def heartbeat_purpose(fixture):
    idle = IDLE_SECONDS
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
    parser.add_argument("--scenario", required=True, choices=[
        "mcp-heartbeat", "silent-client", "silent-client-second-signal", "heartbeat-purpose",
        "silent-network-client", "closing-network-client"])
    args = parser.parse_args()
    network = args.scenario in ("silent-network-client", "closing-network-client")
    fixture = NetworkDaemon(args.binary) if network else IsolatedDaemon(args.binary)
    long_grace = args.scenario in ("mcp-heartbeat", "silent-client-second-signal", "closing-network-client")
    fixture.env["NESTWEAVER_TEST_CONNECTION_GRACE_MS"] = LONG_GRACE_MS if long_grace else "1000"
    if args.scenario == "heartbeat-purpose":
        with_idle_timeout(fixture, IDLE_SECONDS)
    with fixture:
        fixture.bootstrap()
        if network:
            network_client(fixture, args.scenario == "silent-network-client")
        else:
            {"mcp-heartbeat": mcp_heartbeat, "silent-client": silent_client,
             "silent-client-second-signal": silent_client_second_signal,
             "heartbeat-purpose": heartbeat_purpose}[args.scenario](fixture)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
