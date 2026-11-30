#!/usr/bin/env python3
"""count-patterns exit-code regressions through the real CLI and daemon (nw-826).

A spent time budget must exit 75 (EXIT_INCOMPLETE) with `truncated: true` and a
stderr warning; an exact count exits 0; an invalid budget exits 64. The CLI runs
the standard daemon route here: IsolatedDaemon strips NESTWEAVER_* from the
environment, so no bypass variable is present, and the fixture asserts that the
daemon it owns serves the calls.
"""
import argparse
import json
from isolated_daemon import IsolatedDaemon

FILES = 60
LINES_PER_FILE = 30


def patterns():
    """64 distinct patterns (the MCP maximum), several without a usable trigram."""
    found = ['.', r'\w+', r'\s+', r'[a-z]+']
    found += [rf'item{i}\w*' for i in range(60)]
    assert len(found) == len(set(found)) == 64
    return found


def write_corpus(fixture):
    for number in range(FILES):
        body = ''.join(
            f"export const item{number}_{line} = 'value {number} {line} alpha beta gamma';\n"
            for line in range(LINES_PER_FILE))
        (fixture.repo / f'bulk_{number}.js').write_text(body)


def assert_daemon_owned(fixture, owned_pid):
    pid = int(fixture.pidfile.read_text().strip())
    assert pid == owned_pid == fixture.child.pid, (pid, owned_pid, fixture.child.pid)
    assert fixture.child.poll() is None, 'fixture daemon is no longer running'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True)
    args = parser.parse_args()
    with IsolatedDaemon(args.binary) as fixture:
        fixture.bootstrap()
        owned_pid = fixture.child.pid
        assert_daemon_owned(fixture, owned_pid)
        write_corpus(fixture)
        fixture.run('index', '--repo', fixture.repo, '--db', fixture.db, timeout=600)
        fixture.wait_for_indexed_status()
        many = patterns()
        db = ['--db', fixture.db]

        # Incomplete (JSON): exit 75, truncated entries, deadline reason, warning.
        result = fixture.run('count-patterns', *many, '--max-millis', '1', '--json', *db, expected=75)
        counts = json.loads(result.stdout)
        assert counts, 'incomplete run printed no counts'
        cut = [entry for entry in counts if entry.get('truncated') is True]
        assert cut, 'fixture too fast; enlarge corpus'
        assert all(entry.get('truncation_reason') == 'deadline' for entry in cut), cut
        assert 'INCOMPLETE COUNTS' in result.stderr and 'Exit code 75' in result.stderr, result.stderr

        # Incomplete (text): same exit and the per-pattern incomplete line.
        result = fixture.run('count-patterns', *many, '--max-millis', '1', *db, expected=75)
        assert '(incomplete: ' in result.stdout, result.stdout
        assert 'INCOMPLETE COUNTS' in result.stderr, result.stderr

        # Control (a): the same patterns with the maximum budget are exact.
        result = fixture.run('count-patterns', *many, '--max-millis', '600000', '--json', *db, expected=0)
        counts = json.loads(result.stdout)
        assert len(counts) == len(many), len(counts)
        assert all(entry.get('truncated') is False for entry in counts), counts
        assert 'INCOMPLETE COUNTS' not in result.stderr, result.stderr

        # Control (b): an out-of-range budget is a usage error.
        result = fixture.run('count-patterns', 'releaseTarget', '--max-millis', '0', *db, expected=64)
        assert '0 is not in 1..=600000' in result.stderr, result.stderr

        # Control (c): one trigram pattern at the default budget is exact and found.
        result = fixture.run('count-patterns', 'releaseTarget', '--json', *db, expected=0)
        counts = json.loads(result.stdout)
        assert len(counts) == 1 and counts[0]['total_matches'] > 0, counts
        assert counts[0]['truncated'] is False, counts

        assert_daemon_owned(fixture, owned_pid)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
