# LadybugDB 0.22.3 migration fixtures

These are synthetic format-49 databases written with LadybugDB **0.22.3** before
upgrading NestWeaver's engine. They contain no user data. Decompress into a
fresh temporary directory; never open the checked-in files directly.

| File | Purpose |
| --- | --- |
| `upgrade-clean.lbug.zst` | Checkpointed graph |
| `upgrade-clean.lbug.engine-format` | Portable `zero-extend-v1` sidecar |
| `upgrade-wal.lbug.zst` and `upgrade-wal.lbug.wal.zst` | Byte-identical checkpoint plus one committed WAL-only repo |
| `upgrade-wal.lbug.engine-format` | Portable marker for the WAL graph |
| `upgrade-torn.lbug.wal.zst` | The same WAL with its last five bytes removed, for strict replay refusal |

The schema is a snapshot of NestWeaver's 0.22.3-era node and relationship
schema, including the lazy `REFERENCES_CODE` relations. `FixtureList` is an
extra test-only table with a `STRING[]` property. Every relation table has one
row; the `Repo` and `Symbol` primary keys contain non-ASCII text. The graph has
the engine-format, data-instance and publication-identity `Meta` rows. The WAL
adds `repo:default:wal-雪`; it is absent from the clean checkpoint.

The sidecars deliberately contain only the legacy format line: an inode binding
recorded on the generator's temporary filesystem cannot name the extracted
copy. A production sidecar can contain a physical file identity; tests of that
case should explicitly re-stamp the extracted file, not copy the generator's
inode into a fixture.

## Regeneration

```sh
testdata/lbug-0.22.3/regenerate.sh --out /path/to/scratch/output
```

Omit `--out` only when intentionally replacing the fixtures. The standalone
crate and script pin `LBUG_VERSION=0.22.3` and `LBUG_BUILD_FROM_SOURCE=1`; the
script unsets other source and prebuilt-library overrides. Its temporary Cargo
target is separate from the workspace. A cold source build may take minutes.
To reuse an already linked generator built from that exact pinned library, set
`GENERATOR_BIN=/absolute/path/to/generator` instead; self-checks still reject an
unexpected engine version or storage version. The checked-in lockfile pins the
standalone Rust dependency graph. Run only in an isolated directory.

The script checks both file headers, row and relationship counts, non-ASCII
lookups, the array property, and 0.22.3 replay of the WAL on copies. It verifies
that the database bytes beneath the WAL equal the clean checkpoint and tests
strict refusal of a truncated WAL on another copy. It only publishes compressed
files after all checks pass. Rollback and 0.23.1 migration/replay still require
separate tests; the torn WAL is not a checkpoint-failure simulation.
