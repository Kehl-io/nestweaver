"""Verify post-restore startup guidance for a database path with shell punctuation."""

import argparse
import hashlib
import os
from pathlib import Path
import shlex

from isolated_daemon import IsolatedDaemon


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    args = parser.parse_args()
    with IsolatedDaemon(args.binary, timeout=60) as fixture:
        fixture.bootstrap()
        archive = fixture.root / "backup.nwsnap.zst"
        fixture.run("backup", "save", archive, "--db", fixture.db)

        target = fixture.root / "operator's restored data"
        db = target / fixture.db.name
        fingerprint = hashlib.sha256(os.fsencode(db)).hexdigest()
        intent_dir = Path(fixture.env["XDG_STATE_HOME"]) / "nestweaver" / "config-intent" / fingerprint
        intent_dir.mkdir(parents=True, mode=0o700)
        record = intent_dir / "last-successful-config.json"
        record.write_text("{invalid json")
        record.chmod(0o600)

        fixture.env["NESTWEAVER_DIAGNOSTIC_WIDTH"] = "60"
        failed = fixture.run("backup", "restore", archive, "--data-dir", target, "--start", expected=1)
        assert db.is_file(), "the archive must be restored before startup is attempted"
        assert "daemon startup was not confirmed" in failed.stderr, failed.stderr
        assert "cannot honor persisted daemon configuration" in failed.stderr, failed.stderr
        commands = [shlex.split(line) for line in failed.stderr.splitlines()
                    if line.startswith("nestweaver daemon ")]
        assert commands == [
            ["nestweaver", "daemon", "--db", str(db), "status"],
            ["nestweaver", "daemon", "--db", str(db), "start", "--reset"],
        ], failed.stderr


if __name__ == "__main__":
    main()
