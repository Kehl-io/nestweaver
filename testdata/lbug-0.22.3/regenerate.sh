#!/usr/bin/env bash
# Generate and verify isolated 0.22.3 fixtures. See README.md.
# GENERATOR_BIN may name an already-built generator; otherwise the standalone
# pinned crate is built into a temporary target (never the workspace target).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dest="$here"
if [[ "${1:-}" == --out && $# == 2 ]]; then
  mkdir -p "$2"
  dest="$(cd "$2" && pwd)"
elif [[ $# != 0 ]]; then
  echo "usage: $0 [--out DIR]" >&2
  exit 64
fi
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/fixtures" "$work/verify" "$work/torn"
export LBUG_VERSION=0.22.3 LBUG_BUILD_FROM_SOURCE=1
unset LBUG_SOURCE_DIR LBUG_PRECOMPILED_LIBRARY_DIR LBUG_LIBRARY_DIR LBUG_SHARED
if [[ -n "${GENERATOR_BIN:-}" ]]; then
  gen="$GENERATOR_BIN"
else
  (cd "$here/generator" && CARGO_TARGET_DIR="${GENERATOR_TARGET_DIR:-$work/target}" cargo build --locked --release)
  gen="${GENERATOR_TARGET_DIR:-$work/target}/release/nestweaver-lbug-022-fixture"
fi
"$gen" create "$work/fixtures/upgrade-clean.lbug"
cp "$work/fixtures/upgrade-clean.lbug" "$work/fixtures/upgrade-wal.lbug"
"$gen" wal "$work/fixtures/upgrade-wal.lbug"
test -s "$work/fixtures/upgrade-wal.lbug.wal"
cmp "$work/fixtures/upgrade-clean.lbug" "$work/fixtures/upgrade-wal.lbug"
python3 - "$work/fixtures" <<'PY'
import pathlib, struct, sys
root = pathlib.Path(sys.argv[1])
for name in ("upgrade-clean.lbug", "upgrade-wal.lbug"):
    with (root / name).open("rb") as file:
        magic, version = struct.unpack("<4sQ", file.read(12))
    assert (magic, version) == (b"LBUG", 49), (name, magic, version)
    # A portable legacy marker; a device/inode binding would refer to the
    # generator's temporary file and be invalid after extraction.
    (root / (name + ".engine-format")).write_text("zero-extend-v1\n")
PY
cp "$work/fixtures/upgrade-clean.lbug" "$work/verify/clean.lbug"
"$gen" verify-clean "$work/verify/clean.lbug"
cp "$work/fixtures/upgrade-wal.lbug" "$work/fixtures/upgrade-wal.lbug.wal" "$work/verify/"
"$gen" verify-wal "$work/verify/upgrade-wal.lbug"
# Copy the pristine WAL; leave the source fixture untouched while proving
# strict replay refuses a deliberately torn last transaction.
cp "$work/fixtures/upgrade-wal.lbug" "$work/fixtures/upgrade-wal.lbug.wal" "$work/torn/"
python3 - "$work/torn/upgrade-wal.lbug.wal" <<'PY'
import pathlib, sys
path = pathlib.Path(sys.argv[1]); data = path.read_bytes()
assert len(data) > 5
path.write_bytes(data[:-5])
PY
cp "$work/torn/upgrade-wal.lbug.wal" "$work/fixtures/upgrade-torn.lbug.wal"
"$gen" verify-refusal "$work/torn/upgrade-wal.lbug"
for file in upgrade-clean.lbug upgrade-wal.lbug upgrade-wal.lbug.wal upgrade-torn.lbug.wal; do
  zstd -19 -q -f "$work/fixtures/$file" -o "$dest/$file.zst"
done
for file in upgrade-clean.lbug.engine-format upgrade-wal.lbug.engine-format; do
  cp "$work/fixtures/$file" "$dest/$file"
done
printf 'Verified format-49 fixtures written to %s\n' "$dest"
