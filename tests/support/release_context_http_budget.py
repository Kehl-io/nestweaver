#!/usr/bin/env python3
"""Exercise capped context HTTP reads on a generated linked vault.

Uses an already-built native release binary and IsolatedDaemon's private HOME,
XDG paths, DB, daemon ownership and cleanup. This is a bounded response and
latency regression, not a measure of internal graph-expansion work.
"""
import argparse
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import time
import urllib.error
import urllib.request

from isolated_daemon import IsolatedDaemon


NOTE_COUNT = 751
NODE_CAP = 500


def create_vault(root):
    vault = root / "vault"
    vault.mkdir()
    for index in range(NOTE_COUNT):
        links = [f"[[Note{(index + 1) % NOTE_COUNT:03}]]",
                 f"[[Note{(index + 17) % NOTE_COUNT:03}]]"]
        if index == 0:
            links.extend(f"[[Note{target:03}]]"
                         for target in range(1, 401))
        (vault / f"Note{index:03}.md").write_text(
            f"# Note{index:03}\n\n#bench/beta\n\n" + " ".join(links) + "\n")
    return vault


def process_cpu_seconds(pid):
    if os.name != "posix" or not Path(f"/proc/{pid}/stat").exists():
        return None
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def post_context(url, seed):
    request = urllib.request.Request(
        url,
        data=json.dumps({"seeds": [seed]}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    started = time.monotonic()
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            status, body = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, body = error.code, error.read()
    return status, json.loads(body), time.monotonic() - started


def assert_capped_response(payload):
    meta = payload["graph_meta"]
    nodes = payload.get("seeds", []) + payload.get("connected", [])
    node_uids = {node["uid"] for node in nodes}
    assert meta["node_limit"] == NODE_CAP, meta
    assert meta["truncated"] is True, meta
    assert len(nodes) <= NODE_CAP, (len(nodes), meta)
    assert len(payload.get("edges", [])) <= meta["edge_limit"], meta
    assert all(edge["source"] in node_uids and edge["target"] in node_uids
               for edge in payload.get("edges", [])), "returned edge endpoint is absent"


def run_case(fixture, port, label, seed):
    daemon_pid = fixture.child.pid
    daemon_before = process_cpu_seconds(daemon_pid)
    status, payload, elapsed = post_context(
        f"http://127.0.0.1:{port}/api/v1/brain/context", seed)
    daemon_after = process_cpu_seconds(daemon_pid)
    fixture.record(kind="context_http_budget_case", case=label, seed=seed,
                   status=status, elapsed_seconds=elapsed,
                   daemon_cpu_seconds=(daemon_after - daemon_before
                                       if daemon_before is not None and daemon_after is not None
                                       else None), payload=payload, daemon_pid=daemon_pid)
    assert status == 200, (label, status, elapsed, payload.get("error"))
    assert elapsed < 5.0, (label, f"HTTP context exceeded five-second budget: {elapsed:.3f}s")
    assert_capped_response(payload)
    return payload, elapsed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, help="prebuilt native release executable")
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--scratch-root", help="private fixture base (default $NW_FIXTURE_SCRATCH_ROOT or /tmp)")
    args = parser.parse_args()

    fixture = IsolatedDaemon(args.binary, timeout=args.timeout, scratch_root=args.scratch_root)
    print(f"HTTP context evidence: {fixture.root}", flush=True)
    with fixture:
        vault = create_vault(fixture.root)
        index = fixture.run("brain", "add", vault, "--name", "http-budget",
                            "--db", fixture.db, "--json")
        indexed, _ = json.JSONDecoder().raw_decode(index.stdout.lstrip())
        fixture.record(kind="context_http_fixture_index", note_count=NOTE_COUNT,
                       index_result=indexed)
        summary = indexed.get("message", "")
        assert re.search(r"reindexed 751 note\(s\)", summary), indexed
        assert re.search(r"1902 wikilink edge\(s\)", summary), indexed

        port = free_port()
        ui_log_path = fixture.root / "ui.log"
        with ui_log_path.open("w") as ui_log:
            ui = subprocess.Popen(
                [str(fixture.binary), "ui", "--db", str(fixture.db),
                 "--port", str(port), "--no-open"],
                cwd=fixture.root, env=fixture.env, stdin=subprocess.DEVNULL,
                stdout=ui_log, stderr=subprocess.STDOUT, start_new_session=True)
            fixture.record(kind="owned_ui_start", port=port, pid=ui.pid)
            try:
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    if ui.poll() is not None:
                        raise RuntimeError(f"owned UI exited; inspect {ui_log_path}")
                    try:
                        with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=0.5):
                            break
                    except (OSError, urllib.error.URLError):
                        time.sleep(0.1)
                else:
                    raise TimeoutError(f"owned UI did not start; inspect {ui_log_path}")

                hub, hub_seconds = run_case(fixture, port, "hub", "Note000")
                tagged, tag_seconds = run_case(fixture, port, "tag", "#bench/beta")
                assert any(node["title"] == "Note000" for node in hub["seeds"]), hub
                assert any(node["kind"].lower() == "tag" for node in tagged["seeds"]), tagged
                fixture.record(kind="context_http_budget_summary", hub_seconds=hub_seconds,
                               tag_seconds=tag_seconds, passed=True)
            finally:
                if ui.poll() is None:
                    ui.send_signal(signal.SIGTERM)
                try:
                    ui.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    fixture.record(kind="owned_ui_stop_timeout", pid=ui.pid)
                    # The handle proves this is the exact process started above.
                    # Escalate only against that owned, unreaped child.
                    if ui.poll() is None:
                        ui.kill()
                    ui.wait(timeout=10)
                    fixture.record(kind="owned_ui_killed_after_timeout", pid=ui.pid,
                                   exit_code=ui.returncode)
                    raise RuntimeError(f"owned UI {ui.pid} needed forced cleanup; inspect {ui_log_path}")
                fixture.record(kind="owned_ui_stopped", pid=ui.pid, exit_code=ui.returncode)
                if ui.returncode not in (0, -signal.SIGTERM):
                    raise RuntimeError(f"owned UI exited with {ui.returncode}; inspect {ui_log_path}")
    print("release_context_http_budget: PASS", flush=True)


if __name__ == "__main__":
    main()
