#!/usr/bin/env python3
"""Replay a synthetic large Git update against an isolated daemon and graph."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import json
import math
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
from threading import Event
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "support"))
from isolated_daemon import IsolatedDaemon


PREPARING = "local reindex preparation started"
PREPARED = "local reindex preparation finished"
PUBLISHED = "local reindex publication finished"
RESOLVER_STAGES = "local reindex resolver stages finished"
NODE_DELETE = "local reindex file and symbol deletion finished"
EDGE_DELETE = "local reindex edge deletion finished"
BULK_WRITE = "local reindex bulk write finished"
OLD_SYMBOL = "replayOriginalMarker"
LARGE_SYMBOL = "replayLargeMarker"
FINAL_SYMBOL = "replayFinalMarker"


def git(fixture, *args):
    return subprocess.run(
        ["git", "-c", f"core.hooksPath={fixture.git_empty}",
         "-c", "commit.gpgSign=false", "-c", "user.name=Replay Fixture",
         "-c", "user.email=replay@example.invalid", *args],
        cwd=fixture.repo, env=fixture.env, capture_output=True,
        text=True, check=True, timeout=120,
    ).stdout.rstrip("\n")


def create_history(fixture, files):
    changed = max(2, round(files * 5871 / 16062))
    callers = round(files * 6975 / 16062)
    text_files = max(1, round(files * 1028 / 16062))
    fixture.repo.mkdir()
    targets, clients, other, docs = (
        fixture.repo / name for name in ("targets", "clients", "other", "docs")
    )
    for directory in (targets, clients, other, docs):
        directory.mkdir()

    def target(i, number, marker):
        body = f"export function target{i:05}() {{ return {number}; }}\n"
        if i == 0:
            body += f"export function {marker}() {{ return target{i:05}(); }}\n"
        (targets / f"target{i:05}.js").write_text(body)

    for i in range(changed):
        target(i, 1, OLD_SYMBOL)
    for i in range(callers):
        name = f"target{i % changed:05}"
        (clients / f"client{i:05}.js").write_text(
            f"import {{ {name} }} from '../targets/{name}.js';\n"
            f"export function client{i:05}() {{ return {name}(); }}\n"
        )
    for i in range(files - changed - callers):
        (other / f"other{i:05}.js").write_text(f"export const unrelated{i:05} = {i};\n")
    for i in range(text_files):
        (docs / f"readme{i:05}.txt").write_text("original documentation\n")
    git(fixture, "init", "--initial-branch=main", "--template", str(fixture.git_empty))
    git(fixture, "add", ".")
    git(fixture, "commit", "-m", "fixture baseline")
    base = git(fixture, "rev-parse", "HEAD")
    git(fixture, "checkout", "-b", "updates")
    for i in range(changed):
        target(i, 2, LARGE_SYMBOL)
    for i in range(text_files):
        (docs / f"readme{i:05}.txt").write_text("updated documentation\n")
    git(fixture, "commit", "-am", "large update")
    large = git(fixture, "rev-parse", "HEAD")
    target(0, 3, FINAL_SYMBOL)
    target(1, 3, FINAL_SYMBOL)
    git(fixture, "commit", "-am", "two-file follow-up")
    final = git(fixture, "rev-parse", "HEAD")
    git(fixture, "checkout", "main")
    large_paths = len(git(fixture, "diff", "--name-only", base, large).splitlines())
    final_paths = len(git(fixture, "diff", "--name-only", large, final).splitlines())
    if (large_paths, final_paths) != (changed + text_files, 2):
        raise AssertionError(f"unexpected fixture commit sizes: {large_paths}, {final_paths}")
    fixture.record(kind="synthetic_git_history", base=base, large=large, final=final,
                   indexed_source_files=files, changed_source_files=changed,
                   linked_unchanged_files=callers, changed_paths=large_paths,
                   follow_up_paths=final_paths)
    return base, large, final


def cli(fixture, *args, timeout=30):
    return fixture.run(*args, "--db", fixture.db, timeout=timeout)


def indexed_sha(fixture):
    repositories = json.loads(cli(fixture, "list-repos", "--json").stdout)
    return next(repo["indexed_sha"] for repo in repositories
                if Path(repo["root_path"]) == fixture.repo)


def search(fixture, symbol):
    payload = json.loads(cli(fixture, "search", symbol, "--json", timeout=15).stdout)
    return any(row["name"] == symbol for row in payload["results"])


def index_status(fixture):
    status = json.loads(cli(fixture, "brain", "status", "--json").stdout)
    queue = status["index_publication"]["local_reindex"]
    if queue is None:
        # Telemetry deliberately does not wait for the SQLite queue mutex.
        return None
    if not isinstance(queue, dict) or not all(
        isinstance(queue.get(key), int) for key in ("pending", "running")
    ):
        raise AssertionError(f"invalid local reindex queue telemetry: {queue}")
    return queue, status.get("index_publication_owner")


def index_idle(fixture):
    return index_status(fixture) == ({"pending": 0, "running": 0}, None)


def wait_until(description, predicate, timeout, interval=0.2):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        observed = predicate()
        if observed:
            return observed
        time.sleep(interval)
    raise TimeoutError(f"timed out waiting for {description}")


def register_watcher(fixture, evidence):
    log = evidence / "watcher.log"
    with log.open("a") as output:
        start = log.stat().st_size
        process = subprocess.Popen(
            [str(fixture.binary), "watch", str(fixture.repo), "--db", str(fixture.db)],
            cwd=fixture.root, env=fixture.env, stdin=subprocess.DEVNULL,
            stdout=output, stderr=subprocess.STDOUT,
        )
    try:
        def ready():
            if process.poll() is not None:
                raise RuntimeError(f"watcher stopped; inspect {log}")
            with log.open() as report:
                report.seek(start)
                return "via daemon (Ctrl-C to stop)" in report.read()

        wait_until("daemon watcher registration", ready, 30)
        return process
    except BaseException:
        stop_watcher(process)
        raise


def stop_watcher(process):
    if process.poll() is None:
        process.send_signal(signal.SIGINT)
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=10)


def daemon_log_paths(fixture):
    # The foreground child writes its startup diagnostics to stdio, while the
    # tracing subscriber writes structured phases to XDG state's daily logs.
    log_dir = Path(fixture.env["XDG_STATE_HOME"]) / "nestweaver" / fixture.instance
    return [fixture.root / "daemon.log", *sorted(log_dir.glob("daemon.log.*"))]


def daemon_log_cursor(fixture):
    return {path: path.stat().st_size for path in daemon_log_paths(fixture) if path.is_file()}


def daemon_log_since(fixture, cursor):
    chunks = []
    for path in daemon_log_paths(fixture):
        if path.is_file():
            with path.open("rb") as log:
                start = cursor.get(path, 0)
                log.seek(start if path.stat().st_size >= start else 0)
                chunks.append(log.read().decode(errors="replace"))
    return re.sub(r"\x1b\[[0-9;]*m", "", "\n".join(chunks))


def preparation_log(fixture, start, head):
    # A slow checkout can notify the watcher before Git moves HEAD. Witness
    # the attempt for the requested commit, rather than a partial checkout.
    lines = daemon_log_since(fixture, start).splitlines()
    for i in range(len(lines) - 1, -1, -1):
        if PREPARING in lines[i] and f"head={head}" in lines[i]:
            return "\n".join(lines[i:])
    return ""


def sample_resources(fixture):
    sample = subprocess.run(
        ["ps", "-p", str(fixture.child.pid), "-o", "%cpu=,rss="],
        capture_output=True, text=True, check=True, timeout=5,
    ).stdout.split()
    return {"cpu_percent": float(sample[0]), "rss_kib": int(sample[1])}


def sample_foreground(fixture, symbol, stop):
    latencies = []
    resources = []
    while not stop.is_set():
        started = time.monotonic()
        search(fixture, symbol)
        latencies.append(time.monotonic() - started)
        resources.append(sample_resources(fixture))
        stop.wait(0.15)
    if not latencies:
        raise AssertionError("the foreground probe missed the update")
    return {
        "query_samples": len(latencies),
        "foreground_query_p95_seconds": sorted(latencies)[math.ceil(0.95 * len(latencies)) - 1],
        "foreground_query_max_seconds": max(latencies),
        "maximum_sampled_cpu_percent": max(row["cpu_percent"] for row in resources),
        "maximum_sampled_rss_kib": max(row["rss_kib"] for row in resources),
    }


def observe_foreground(fixture, symbol, operation):
    stop = Event()
    with ThreadPoolExecutor(max_workers=1) as worker:
        probe = worker.submit(sample_foreground, fixture, symbol, stop)
        try:
            operation()
        finally:
            stop.set()
        return probe.result()


def stage_fields(log, marker, fields):
    rows = [line for line in log.splitlines() if marker in line]
    if not rows:
        return None
    matches = {field: re.search(rf"\b{field}=(\d+)", rows[-1]) for field in fields}
    if not all(matches.values()):
        raise AssertionError(f"local reindex timing was incomplete: {rows[-1]}")
    return {field: int(match[1]) for field, match in matches.items()}


def publication_timings(fixture, cursor):
    log = daemon_log_since(fixture, cursor)
    if not any(PUBLISHED in line and "succeeded=true" in line for line in log.splitlines()):
        return None
    return {
        "preparation": stage_fields(log, PREPARED,
                                    ("prepare_ms", "type_env_ms", "resolver_ms", "resolved_files")),
        "resolution": stage_fields(log, RESOLVER_STAGES,
                                   ("workspace_ms", "resolver_setup_ms", "reference_ms")),
        "publication": stage_fields(log, PUBLISHED, ("gate_wait_ms", "gate_hold_ms")),
        "node_deletion": stage_fields(log, NODE_DELETE, ("delete_ms",)),
        "edge_deletion": stage_fields(log, EDGE_DELETE, ("delete_ms",)),
        "bulk_write": stage_fields(log, BULK_WRITE, ("file_write_ms", "edge_write_ms", "commit_ms")),
    }


def kill_owned_daemon(fixture, evidence):
    child = fixture.child
    if child.poll() is not None or int(fixture.pidfile.read_text().strip()) != child.pid:
        raise RuntimeError("fixture no longer owns the daemon being interrupted")
    child.kill()
    if child.wait(timeout=15) != -signal.SIGKILL:
        raise RuntimeError("fixture daemon did not receive the intended interruption")
    fixture.log.close()
    (evidence / "daemon-before-restart.log").write_text(daemon_log_since(fixture, {}))
    fixture.record(kind="abrupt_interruption", pid=child.pid)
    fixture.child = None


def graph_fingerprint(fixture, path):
    cli(fixture, "export", "--format", "cypher", "--scope", "code",
        "--output", path, timeout=180)
    graph = Counter()
    for line in path.read_text().splitlines():
        if line.startswith("CREATE (:Symbol "):
            # Publication-time PageRank is derived independently of graph content.
            line = re.sub(r", pagerank: [0-9.]+(?=\}\);$)", "", line)
        if line.startswith(("CREATE ", "MATCH ")):
            graph[line] += 1
    return graph


def run_replay(fixture, evidence, files, timeout):
    base, large, final = create_history(fixture, files)
    cli(fixture, "index", "--repo", fixture.repo, timeout=timeout)
    if indexed_sha(fixture) != base or not search(fixture, OLD_SYMBOL):
        raise AssertionError("the base index never recorded the old graph")

    vault = fixture.root / "unrelated-vault"
    vault.mkdir()
    (vault / "Evidence.md").write_text("# Unrelated writer\n\nA concurrent vault update.\n")

    watcher = register_watcher(fixture, evidence)
    try:
        start = daemon_log_cursor(fixture)
        began = time.monotonic()
        git(fixture, "merge", "--ff-only", large)
        wait_until(PREPARING, lambda: preparation_log(fixture, start, large), timeout, interval=0.05)
        with ThreadPoolExecutor(max_workers=3) as workers:
            write = workers.submit(cli, fixture, "brain", "add", vault, timeout=30)
            read = workers.submit(search, fixture, OLD_SYMBOL)
            state = workers.submit(wait_until, "local queue telemetry",
                                   lambda: index_status(fixture), 5, 0.05)
            if not read.result():
                raise AssertionError("the previous index was unreadable during preparation")
            queue, publication_owner = state.result()
            local_publication = (publication_owner or {}).get("operation") == "local reindex publication"
            if queue["running"] != 1 or local_publication:
                raise AssertionError(f"expected one preparation outside publication: {queue}")
            write.result()
        if indexed_sha(fixture) != base or PREPARED in preparation_log(fixture, start, large):
            raise AssertionError("missed the pre-publication interruption window")
        fixture.record(kind="concurrent_work_during_preparation", previous_graph_readable=True,
                       still_indexed=base, elapsed_seconds=time.monotonic() - began,
                       queue=queue, **sample_resources(fixture))
        kill_owned_daemon(fixture, evidence)
    finally:
        stop_watcher(watcher)

    restart_cursor = daemon_log_cursor(fixture)
    fixture.start()
    # No watcher registration or manual index here: the queue must recover the
    # large update by itself, even though its original watcher process is gone.
    if indexed_sha(fixture) != base or not search(fixture, OLD_SYMBOL):
        raise AssertionError("the previous graph was unavailable after interruption")
    fixture.record(kind="readable_after_interruption", sha=base)
    def await_large():
        wait_until("large revision after daemon restart",
                   lambda: indexed_sha(fixture) == large and search(fixture, LARGE_SYMBOL),
                   timeout, interval=0.25)
        wait_until("publication timing", lambda: publication_timings(fixture, restart_cursor)
                   is not None, 30)

    large_samples = observe_foreground(fixture, LARGE_SYMBOL, await_large)
    timings = publication_timings(fixture, restart_cursor)
    if not all(timings.values()):
        raise AssertionError(f"replay missed a required graph update phase: {timings}")
    fixture.record(kind="large_revision_searchable", sha=large,
                   elapsed_seconds=time.monotonic() - began, **timings, **large_samples)

    # Leave the restarted daemon unwatched. This is a new Git update, so
    # restart recovery of the earlier queue entry alone cannot pick it up.
    wait_until("the earlier local index to settle", lambda: index_idle(fixture), 90)
    follow_up_cursor = daemon_log_cursor(fixture)
    began = time.monotonic()

    def await_follow_up():
        git(fixture, "merge", "--ff-only", final)
        wait_until("latest two-file revision without a watcher",
                   lambda: indexed_sha(fixture) == final and search(fixture, FINAL_SYMBOL),
                   timeout, interval=0.25)
        wait_until("the local index and its publication to settle", lambda: index_idle(fixture), 90)

    follow_up_samples = observe_foreground(fixture, FINAL_SYMBOL, await_follow_up)
    if not preparation_log(fixture, follow_up_cursor, final):
        raise AssertionError("the unwatched Git update never entered the local reindex worker")
    if search(fixture, OLD_SYMBOL) or search(fixture, LARGE_SYMBOL):
        raise AssertionError("obsolete symbols survived the two-file update")
    fixture.record(kind="follow_up_revision_searchable", sha=final, watcher_attached=False,
                   elapsed_seconds=time.monotonic() - began, **follow_up_samples)

    indexed = graph_fingerprint(fixture, fixture.root / "updated.cypher")
    with IsolatedDaemon(fixture.binary, timeout=180) as rebuilt:
        cli(rebuilt, "index", "--repo", fixture.repo, timeout=timeout)
        reference = graph_fingerprint(rebuilt, rebuilt.root / "clean.cypher")
    if indexed != reference:
        fixture.record(kind="graph_difference", missing=list((reference - indexed).items())[:15],
                       extra=list((indexed - reference).items())[:15])
        raise AssertionError("the automatically updated graph differed from a clean rebuild")
    if not any("[:CALLS " in row for row in indexed):
        raise AssertionError("the fixture produced no resolved call edges")
    fixture.record(kind="PASS", exported_rows=indexed.total())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--evidence", required=True, type=Path)
    parser.add_argument("--files", type=int, default=16062)
    parser.add_argument("--timeout", type=int, default=600)
    args = parser.parse_args()
    if args.files < 1600 or args.timeout <= 0:
        parser.error("require at least 1600 files to exercise catch-up and a positive timeout")
    args.evidence.mkdir(parents=True, exist_ok=False)
    fixture = IsolatedDaemon(args.binary, timeout=180)
    fixture.env["RUST_LOG"] = (
        "info,nestweaver_engine::content_reader=debug,nestweaver_daemon::server::local_reindex=debug"
    )
    trace = args.evidence / "daemon.log"
    try:
        with fixture:
            try:
                run_replay(fixture, args.evidence, args.files, args.timeout)
            finally:
                # Closing an ephemeral daemon can retire its persistent trace.
                trace.write_text(daemon_log_since(fixture, {}))
    finally:
        if not trace.exists():
            trace.write_text(daemon_log_since(fixture, {}))
        source = fixture.root / "evidence.jsonl"
        if source.exists():
            shutil.copyfile(source, args.evidence / source.name)


if __name__ == "__main__":
    main()
