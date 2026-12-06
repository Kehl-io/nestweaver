#!/usr/bin/env python3
"""Qualify MCP mutations on a private long-path socket with a prebuilt binary.

This is a positive control, not proof of exactly-once execution or disconnect
retention. It never connects to an unowned daemon and preserves fixture evidence.
"""
import argparse
import json
import os
from pathlib import Path
import tempfile

from release_routes import RouteDaemon, bootstrap


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--timeout", type=int, default=120)
    args = parser.parse_args()
    if not 1 <= args.timeout <= 600:
        parser.error("timeout must be between 1 and 600 seconds")
    # A 52-byte owned base makes the normal runtime socket overlong while the
    # fixture's separate socket-fallback root still fits sockaddr_un.
    base = Path(tempfile.mkdtemp(prefix="nw-fallback-", dir="/tmp")).resolve()
    padding = 52 - len(os.fsencode(base)) - 1
    if padding < 1:
        raise RuntimeError("temporary path too long to construct the fixture")
    scratch = base / ("x" * padding)
    scratch.mkdir(mode=0o700)
    fixture = RouteDaemon(Path(args.binary), args.timeout, scratch_root=scratch)
    print(f"socket fallback evidence: {fixture.root}", flush=True)
    with fixture:
        assert fixture.socket_path.parent.parent == fixture.root / "sock"
        bootstrap(fixture)
        fixture.owned()
        uid = fixture.visible_uid
        mutation = {"uid": uid, "key": "fallback_probe", "value": "owned"}
        result = fixture.call("admin", "set_extension", mutation)
        observed = fixture.call("admin", "query_extensions", {"uid": uid})
        assert observed.get("uid") == uid, observed
        assert observed.get("properties", {}).get("fallback_probe") == "owned", observed
        before = observed.get("properties", {}).copy()
        status, _, _ = fixture.http("wrong", "tools/call", {
            "name": "set_extension", "arguments": {**mutation, "value": "refused"}})
        assert status == 401, status
        observed = fixture.call("admin", "query_extensions", {"uid": uid})
        assert observed.get("uid") == uid and observed.get("properties") == before, observed
        # A valid but repository-restricted caller is distinct from a bad token.
        status, _, denied = fixture.http("query", "tools/call", {
            "name": "set_extension", "arguments": {**mutation, "value": "restricted-change"}})
        assert status in (200, 403), (status, denied)
        assert status == 403 or "error" in denied or denied.get("result", {}).get("isError") is True, denied
        assert "restricted-change" not in json.dumps(denied), denied
        observed = fixture.call("admin", "query_extensions", {"uid": uid})
        assert observed.get("uid") == uid and observed.get("properties") == before, observed
        removed = fixture.call("admin", "unset_extension", {"uid": uid, "key": "fallback_probe"})
        assert removed.get("removed") is True, removed
        observed = fixture.call("admin", "query_extensions", {"uid": uid})
        assert observed.get("uid") == uid, observed
        assert "fallback_probe" not in observed.get("properties", {}), observed
        fixture.owned()
        fixture.record(kind="socket_fallback_positive_control", socket=str(fixture.socket_path),
                       daemon_pid=fixture.child.pid, mutation=result, passed=True)
    print(f"socket fallback positive control passed; evidence: {fixture.root}")


if __name__ == "__main__":
    main()
