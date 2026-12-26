"""Check daemon Git catch-up while running and across a stopped interval."""

import argparse
import json
import os
import shutil
import signal
import subprocess
import time

from isolated_daemon import IsolatedDaemon


def set_origin(fixture, url):
    subprocess.run(["git", "remote", "add", "origin", url], cwd=fixture.repo,
                   env=fixture.env, capture_output=True, check=True, timeout=10)


def git(fixture, *args):
    command = [
        "git", "-c", f"core.hooksPath={fixture.git_empty}", "-c", "commit.gpgSign=false",
        "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
    ]
    return subprocess.check_output([*command, *args], cwd=fixture.repo,
                                   env=fixture.env, text=True, timeout=20).strip()


def delay_publication_head_check(fixture):
    real_git = shutil.which("git", path=fixture.env["PATH"])
    assert real_git is not None
    bin_dir = fixture.root / "slow-git"
    bin_dir.mkdir()
    wrapper = bin_dir / "git"
    # The census uses HEAD^{commit}. Delay the separate automatic index
    # verification while leaving the discovery pass and ordinary Git alone.
    wrapper.write_text('''#!/bin/sh
if [ "$#" = 3 ] && [ "$1" = rev-parse ] && [ "$2" = --verify ] && [ "$3" = HEAD ]; then
    sleep 0.8
fi
exec "$NW_FIXTURE_REAL_GIT" "$@"
''')
    wrapper.chmod(0o700)
    fixture.env["NW_FIXTURE_REAL_GIT"] = real_git
    fixture.env["PATH"] = os.pathsep.join((str(bin_dir), fixture.env["PATH"]))


def commit(fixture, marker):
    (fixture.repo / "main.js").write_text(f"export function {marker}() {{ return 1; }}\n")
    git(fixture, "commit", "-am", marker)
    return git(fixture, "rev-parse", "HEAD")


def wait_for_revision(fixture, revision, marker):
    deadline = time.monotonic() + 45
    indexed = None
    queue = None
    while time.monotonic() < deadline:
        result = fixture.run("list-repos", "--db", fixture.db, "--json", timeout=15)
        indexed = next(
            (row["indexed_sha"] for row in json.loads(result.stdout)
             if row.get("root_path") == str(fixture.repo)),
            None,
        )
        if indexed == revision:
            result = fixture.run("search", marker, "--db", fixture.db, "--json", timeout=15)
            if any(row["name"] == marker for row in json.loads(result.stdout)["results"]):
                status = fixture.run("brain", "status", "--db", fixture.db, "--json", timeout=15)
                queue = json.loads(status.stdout)["index_publication"]["local_reindex"]
                if queue == {"pending": 0, "running": 0}:
                    fixture.record(kind="git_revision_searchable", revision=revision,
                                   marker=marker, queue=queue)
                    return
        time.sleep(0.25)
    raise AssertionError(f"wanted searchable {revision} ({marker}), last indexed {indexed}, queue {queue}")


def check_watched_head(fixture, before, decoy, origin):
    log = fixture.root / "watcher.log"
    with log.open("w") as output:
        watcher = subprocess.Popen(
            [str(fixture.binary), "watch", str(fixture.repo), "--db", str(fixture.db)],
            cwd=fixture.root, env=fixture.env, stdin=subprocess.DEVNULL,
            stdout=output, stderr=subprocess.STDOUT,
        )
    try:
        deadline = time.monotonic() + 15
        while "via daemon (Ctrl-C to stop)" not in log.read_text():
            assert watcher.poll() is None and time.monotonic() < deadline, log.read_text()
            time.sleep(0.1)

        # The foreign commit has identical source bytes. The watcher must
        # leave the real HEAD current, then record a genuine watched advance.
        def check_revision():
            assert watcher.poll() is None, log.read_text()
            [row] = json.loads(fixture.run("list-repos", "--db", fixture.db, "--json").stdout)
            assert row["url"] == origin and row["indexed_sha"] != decoy, row
            return row["indexed_sha"]

        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            assert check_revision() == before
            time.sleep(0.2)
        git(fixture, "commit", "--allow-empty", "-m", "real watched HEAD advance")
        after = git(fixture, "rev-parse", "HEAD")
        deadline = time.monotonic() + 20
        while check_revision() != after:
            assert time.monotonic() < deadline, "watcher did not record the registered HEAD"
            time.sleep(0.2)
        fixture.record(kind="watched_git_head_verified", before=before, after=after, decoy=decoy)
    finally:
        if watcher.poll() is None:
            watcher.send_signal(signal.SIGINT)
            try:
                watcher.wait(timeout=15)
            except subprocess.TimeoutExpired:
                watcher.kill()
                watcher.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    args = parser.parse_args()
    fixture = IsolatedDaemon(args.binary, timeout=60)
    fixture.repo = fixture.root / "repo with\na newline"
    print(f"Local Git catch-up fixture: {fixture.root}", flush=True)
    with fixture:
        delay_publication_head_check(fixture)
        fixture.create_repository()
        origin = "https://example.invalid/fixture/registered"
        set_origin(fixture, origin)
        fixture.run("index", "--repo", fixture.repo, "--db", fixture.db)
        running = commit(fixture, "committedWhileDaemonRunning")
        wait_for_revision(fixture, running, "committedWhileDaemonRunning")

        fixture.stop_owned_daemon()
        fixture.log.close()
        offline = commit(fixture, "committedWhileDaemonStopped")

        # Starting a daemon from a Git hook or shell can inherit the identity
        # of an entirely different checkout. It should still index its own.
        registered = fixture.repo
        fixture.repo = fixture.root / "unrelated-checkout"
        fixture.create_repository()
        set_origin(fixture, "https://example.invalid/fixture/unrelated")
        decoy = commit(fixture, "committedWhileDaemonStopped")
        decoy_tree = git(fixture, "rev-parse", "HEAD^{tree}")
        unrelated = fixture.repo
        fixture.repo = registered
        assert decoy != offline and git(fixture, "rev-parse", "HEAD^{tree}") == decoy_tree
        clean_env = fixture.env
        try:
            fixture.env = dict(clean_env, GIT_DIR=str(unrelated / ".git"))
            fixture.start()
        finally:
            fixture.env = clean_env
        wait_for_revision(fixture, offline, "committedWhileDaemonStopped")

        # The CLI freshness route and foreground index must use the same
        # checkout as automatic catch-up, even with independently set env.
        try:
            fixture.env = dict(clean_env, GIT_DIR=str(unrelated / ".git"))
            stale_check = fixture.run("stale-check", "--db", fixture.db, "--json")
            [row] = json.loads(stale_check.stdout)["repos"]
            assert row["current_head"] == offline and not row["is_stale"], row
            fixture.run("index", "--repo", registered, "--db", fixture.db, "--force")
            [row] = json.loads(fixture.run("list-repos", "--db", fixture.db, "--json").stdout)
            assert row["indexed_sha"] == offline and row["url"] == origin, row
        finally:
            fixture.env = clean_env

        check_watched_head(fixture, offline, decoy, origin)


if __name__ == "__main__":
    main()
