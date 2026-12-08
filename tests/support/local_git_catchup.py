"""Check daemon Git catch-up while running and across a stopped interval."""

import argparse
import json
import subprocess
import time

from isolated_daemon import IsolatedDaemon


def set_origin(fixture, url):
    subprocess.run(["git", "remote", "add", "origin", url], cwd=fixture.repo,
                   env=fixture.env, capture_output=True, check=True, timeout=10)


def commit(fixture, marker):
    (fixture.repo / "main.js").write_text(f"export function {marker}() {{ return 1; }}\n")
    command = [
        "git", "-c", f"core.hooksPath={fixture.git_empty}", "-c", "commit.gpgSign=false",
        "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
    ]
    subprocess.run([*command, "commit", "-am", marker], cwd=fixture.repo,
                   env=fixture.env, capture_output=True, check=True, timeout=20)
    return subprocess.check_output([*command, "rev-parse", "HEAD"], cwd=fixture.repo,
                                   env=fixture.env, text=True, timeout=10).strip()


def wait_for_revision(fixture, revision, marker):
    deadline = time.monotonic() + 45
    indexed = None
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
                fixture.record(kind="git_revision_searchable", revision=revision, marker=marker)
                return
        time.sleep(0.25)
    raise AssertionError(f"wanted searchable {revision} ({marker}), last indexed {indexed}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    args = parser.parse_args()
    fixture = IsolatedDaemon(args.binary, timeout=60)
    fixture.repo = fixture.root / "repo with\na newline"
    print(f"Local Git catch-up fixture: {fixture.root}", flush=True)
    with fixture:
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
        commit(fixture, "unrelatedGitMarker")
        unrelated = fixture.repo
        fixture.repo = registered
        clean_env = fixture.env
        try:
            fixture.env = dict(clean_env, GIT_DIR=str(unrelated / ".git"),
                               GIT_WORK_TREE=str(unrelated))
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


if __name__ == "__main__":
    main()
