# Torn WAL recovery feasibility (nw-1048)

**Keep strict replay.** The available evidence establishes no acknowledgement-safe, generation-bound cut for a LadybugDB 0.23.1 WAL. Preserve the original database and its sidecars. Moving aside the WAL can discard acknowledged work since the last checkpoint.

## What the pinned engine establishes

The source inspected is the published [lbug 0.23.1 crate](https://static.crates.io/crates/lbug/lbug-0.23.1.crate), SHA-256 `5ff2e8d286d37de0587741e3b4fb7e24092781c72e6154dacb65d76500dd3eb6`, matching `Cargo.lock`. Line references below are to its bundled `lbug-src`. NestWeaver explicitly enables strict replay and disables multi-writes in `crates/nestweaver-store/src/db.rs:1521-1522`.

- `src/storage/wal/wal.cpp:43-62,295-345` serializes the local WAL, increments an in-memory commit sequence, and waits for file sync (and, when needed, parent-directory sync) before the durability wait returns. That is useful ordering, but neither the sequence nor a generation-bound durable byte boundary is exposed as an application recovery receipt here. A file size observed later is not itself such a receipt.
- `wal.cpp:92-155,230-275` rotates the active WAL to a checkpoint WAL and retires files; `transaction/transaction_manager.cpp:281-318` distinguishes sync uncertainty and checkpoint-dependent operations. A pathname and offset alone cannot identify the relevant generation or prove the corresponding checkpoint/base/sidecars are consistent. A sync failure can leave a commit present even though the caller received an error; its outcome is uncertain, not evidence that the transaction is absent.
- `wal_replayer.cpp:1043-1133` tracks committed offsets while parsing, but catches arbitrary deserialization failures in non-strict mode. It cannot establish from that exception alone that corruption is confined to the final append. Strict replay is necessary after any hypothetical cut, but successful parsing alone does not prove that acknowledged data was retained or that a later intact commit was not discarded.

## WAL sync failure during a write

A write reporting a WAL sync failure has an unknown outcome until successful reopen and readback. Do not retry the mutation based on the error alone. Wait for the database reopen to complete, then read the affected record or publication state through the normal query path. If the reopen remains blocked, repair the underlying storage I/O fault and preserve the database, active WAL, frozen WAL and other sidecars. A WAL move-aside is not a remedy for an uncertain commit.

## Required boundary and refusal cases

A future design needs an engine-supported, durable receipt or equivalent protocol tying the exact committed byte boundary and acknowledged transaction ordering to a unique WAL generation and compatible checkpoint/base state, persisted before the corresponding success is exposed. It must cover rotation, checkpoint records and sidecars, crashes between each persistence step, and ambiguous fsync outcomes. A repair would additionally need independently established evidence that the damaged bytes are only the failed append, plus strict replay and an independent known-commit content oracle on a complete disposable copy. Hash and preserve the original database and every sidecar before and after any experiment. A receipt alone does not rule out earlier corruption or later acknowledged commits.

Refuse recovery if the boundary is missing, stale, or tied to another generation, or if the checkpoint state is uncertain. Possible mid-log corruption, later commits, and ambiguous fsync failures also require refusal unless recovery can account for every acknowledged commit. An error offset, a file length, the last parseable commit, and a successful strict open are individually insufficient to establish preservation.

## Evidence and limits

The historical 0.22.3 file-size-limit fixture recorded a pre-failure length of 17,699,272 bytes. A copy cut at that recorded boundary opened with all 192 notes from 14 successful rounds. Strict replay refused a cut inside the failed transaction. This result applies to that fixture with its independently recorded boundary. Fourteen of fourteen append-failure restarts in that investigation refused strict open.

The December 13 repeat on 12.4.1 and its successor candidate confirmed strict refusal after a size-limited append. Its finding records the warning about losing post-checkpoint commits on move-aside. The original scratch workspace and its named fixtures, `efbig-old3` and `efbig-main4`, are unavailable. The repository's sealed torn fixture uses LadybugDB 0.22.3.

Two attempts with the checksum-verified 12.4.2 Linux release ended before the first database write. The daemon reported `No such file or directory` for its publication lock in the private Bubblewrap namespace. An explicit daemon start and pre-created private XDG directories and database parent produced the same result. The scope capped memory at 512 MiB with swap disabled and a 64 MiB buffer pool.

A 0.23.1 strict-reopen demonstration with original-fixture hashes and independent commit readback remains outstanding. Beads nw-1048, nw-1035, nw-1036, and nw-1049 record the earlier findings and uncertain-outcome cases.
