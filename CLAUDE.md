# NestWeaver

## Build & Test

```sh
cargo build                                                 # build all crates
cargo build --release                                       # release binary
cargo test                                                  # run all tests
just test-crate nestweaver-schema                           # test one crate — NOT `cargo test -p`
cargo clippy --workspace --all-targets -- -D warnings       # lint (zero warnings)
cargo fmt --all -- --check                                  # format check
cargo fmt --all                                             # format in place
```

**Use `just test-crate`, never a bare `cargo test -p <crate>`.** `-p` resolves
features for that package alone, while a workspace run unifies them across
dependents. Affected crates therefore run **fewer tests under `-p` and still
report `ok`**. Measured on `5e9e0f0`, bare `-p` / `--all-features` / `--workspace`:

| crate | `-p` | `--all-features` | `--workspace` |
| --- | --- | --- | --- |
| `nestweaver-daemon` | 238 | 264 | 264 |
| `nestweaver-mcp` | 154 | 180 | 180 |

The recipe starts from every feature the package declares (read from
`cargo metadata`), not a per-crate list, because every feature unification can
activate on a package is one of that package's own features — so that set is a
superset and can never cover less.
Guessing the list is unreliable: `--features embed` looks right and leaves
`nestweaver-mcp` at 154, since what it actually needs is `daemon`.

Off macOS the recipe passes every feature except those enabling `metal`
(`nestweaver-embed`, the root `nestweaver` and `nestweaver-daemon` have one),
because `metal` pulls `objc2` and does not compile on Linux. It also leaves out
the CI-only `ci-direct-tests`.

Switching between `-p` and `--workspace` also re-resolves features, which
re-fingerprints the build and forces a full `lbug` C++ rebuild. Pick one shape
per working tree and keep it.

A clean clone links with no extra linker flags. Only one copy of zstd is in the
binary: `liblbug.a` vendors it, and Rust code reaches that copy through
`nestweaver_store::zstd` rather than the `zstd` crate. Do not add a `zstd`
dependency back — that reintroduces `zstd-sys`, a second complete copy, and the
duplicate-symbol link failure that `-Wl,--allow-multiple-definition` used to
suppress.

## Daemon Architecture

All CLI commands and MCP tool calls route through a background daemon process
that owns the LadybugDB write lock. The daemon auto-starts on the first CLI
invocation and self-terminates after an idle timeout. The client auto-restarts
the daemon only when the client is provably newer. Older or unorderable clients
require an update or an explicit operator-controlled rollback.

**One shutdown path.** Both operator-initiated routes — the gRPC `Shutdown` RPC
(`daemon restart`) and SIGTERM (`daemon stop`) — go through
`begin_shutdown_drain` in `crates/nestweaver-daemon/src/server.rs`, which runs
the same drain loop and emits the same messages. Neither broadcasts shutdown up
front, so **listeners stay up and reads keep being served while writes drain**.
An idle daemon still exits immediately: the drain tests its counters before its
first sleep. `NESTWEAVER_DRAIN_TIMEOUT_SECS` governs both routes.

**`daemon stop` does not escalate automatically.** It waits up to the stop grace
and then, if the daemon is still draining, **reports and stands down** — it
leaves the daemon running, re-probes the socket so its claim about read service
is observed rather than assumed, and exits non-zero. It does not SIGKILL.
Automatic escalation was the defect: nothing in the process can abort a
`spawn_blocking` write, and the graph store is not crash-safe, so an automatic
SIGKILL performed on a timer exactly the crash declined at the drain ceiling on
nw-126 evidence (a SIGKILLed daemon left a stale 42-byte WAL that made a live
5.6 GB database look absent). Ending an in-flight write is an explicit operator
act: `nestweaver daemon stop --force`, or `kill -9 <pid>`.

**Two client-side paths still do escalate, and this change did not touch them.**
`nestweaver_daemon::lifecycle::stop_legacy_hash_daemon` and the legacy
`$TMPDIR`-path cleanup in `nestweaver-client/src/autostart.rs` both do
SIGTERM → 2s → SIGKILL when autostart finds a *legacy* daemon holding the DB
write lock. Two seconds is far inside a drain, so either can SIGKILL a daemon
that is draining correctly — the nw-126 crash, on a 2-second fuse. Both are
migration paths (pre-SHA-256 instance IDs; pre-v0.26.2 `$TMPDIR` sockets) and
neither is on the `daemon stop` route, but "nothing escalates automatically" is
true of `daemon stop` only, not of the binary as a whole.

**The drain is monotone over the gRPC surface.** Once shutdown starts,
`ConnectionGuard::write` refuses new writes with `UNAVAILABLE`. This is not a
nicety: because listeners now stay up by design, without it a webhook feed,
watcher, MCP client or agent loop could start a new write minutes into a drain
and reset the drain's exit condition indefinitely — leaving `--force`/`kill -9`
as the only way out, which would make the unsafe kill *more* likely on a busy
daemon, not less. Reads are deliberately not gated, and every gated RPC takes the
guard BEFORE the write gate so a refusal is immediate rather than queued behind
the in-flight write.

The claim is scoped to gRPC on purpose. The **web admin** routes
(`nestweaver-web/src/routes/admin.rs`) take the write gate but no
`ConnectionGuard::write`, and `AdminState` is never handed `shutdown_started`, so
they can neither be refused nor consult the flag. They are also invisible to the
drain's exit condition, which means the drain neither waits for them nor is
extended by them. Pre-existing, not introduced or fixed here.

**Under a process supervisor none of that is a guarantee.** The unbounded drain
describes what this process does with SIGTERM; a supervisor that SIGKILLs on its
own timer still does, and nothing here can prevent it. The repo ships **no
systemd unit** — on Linux `daemon start` spawns a bare detached process
supervised by nothing, and that is the case this change fully fixes. The macOS
launchd plist now sets `ExitTimeOut` to the drain ceiling + 60 (the key was
absent, so launchd applied its 20s default), and `docker-compose.yml`'s
`stop_grace_period` is raised to 720s — but both remain hard deadlines that
SIGKILL a draining daemon. **The interactive case is fixed; the supervised case
remains exposed until the graph store is crash-safe.** See
`docs/guide/daemon-shutdown.md`.

`NESTWEAVER_DRAIN_TIMEOUT_SECS` (default 660s) still means two different things
depending on what is still in flight. While a WRITE RPC is running it is a
reporting threshold, not a kill switch — those run on
`spawn_blocking` threads that cannot be aborted, so past the ceiling the daemon
keeps waiting, keeps serving reads, and logs what it is waiting on; an operator
SIGKILL (`daemon stop --force` or `kill -9`) is the only thing that ends a stuck
write, and nothing does it automatically. A genuinely running INDEX job is
treated the same way: the drain consults the worker pool's own in-flight
counter (`DaemonState::indexing_in_flight`, shared into the worker's
`IndexingStatus` so the worker — not the flag — is the authority on whether a
job is running), and a job that is genuinely in flight past the ceiling gets
the same unbounded wait with reads still served. A STUCK flag is
not waited on at all (nw-830): `indexing_active` set with no worker job in
flight and no write — the worker idle in breaker backoff, or jobs merely queued
behind a drained pool — cannot clear by itself, so the drain exits promptly
(logging that the flag is stale; queued jobs stay `pending` for the next start).
The worker also stops claiming once `shutdown_started` is set, which
`POST /admin/api/resume` cannot clear, and `resume` itself is refused with 503
during shutdown (nw-881). One honest limit: a job
that is in-flight but truly wedged is indistinguishable from a slow one, so it
gets the unbounded wait — the same operator escape (`daemon stop --force` /
`kill -9`) applies, and reads stay up in the meantime, which the old bounded
branch could not say. During a write drain MOST reads keep being served —
`embed` and `plan_embed` are the exception, they take the same write gate and
block until the write finishes.

**The index CPU budget is OFF by default (nw-814).** It was added on the
belief that macOS (runningboardd) kills a process using 90s of CPU in 180s.
It does not. The real mechanism is the kernel CPU usage monitor, and it is
**per THREAD**, not per process: `posix_spawn` arms "a task-wide, per-thread
CPU usage limit … if any one thread exceeds the limit" (XNU
`bsd/kern/kern_exec.c`), defaulting to 50% of one core over 180s
(`DEFAULT_CPUMON_PERCENTAGE`/`DEFAULT_CPUMON_INTERVAL` in
`osfmk/kern/task_policy.c`). Only a spawner that asks arms it — launchd does
for its jobs, a shell does not. And it is **non-fatal** unless the process
opts in via `proc_rlimit_control(RLIMIT_CPU_USAGE_MONITOR, CPUMON_MAKE_FATAL)`,
which NestWeaver never calls: the system raises `EXC_RESOURCE`, writes a
`*.cpu_resource.diag` with "Action taken: none", and the process keeps running
(Apple, <https://developer.apple.com/documentation/xcode/exc_resource>: a
`NON-FATAL CONDITION` report is generated "without actually terminating the
process"). A live launchd probe on macOS 27 tripped the monitor and ran on.
Parse workers still run at `QOS_CLASS_UTILITY` on macOS, which is what keeps
the machine responsive during an index.

Setting `NESTWEAVER_INDEX_CPU_PERCENT` to 1–40 opts in to the nw-812 budget:
the average percent of ONE core the daemon's process CPU (all threads, since
process start) may use over a rolling 180s window (40 = 72s per 180s, also the
maximum). 1–11 are raised to 12 (21.6s): a budget at or under the 20s write
reserve leaves no headroom for the pre-write wait below. The budget is one per process, so back-to-back
indexes share it. Parse and type-env workers only wait once the window
exceeds the budget. The write phase runs under the write gate and is never
throttled; instead, before taking the gate an index waits until the window
holds at most budget minus a 20s write reserve, and no wait ever happens
while the gate is held. Unset, `0`, `>=100`, an unparsable value and 41–99
(including `50`, the pre-nw-812 default an older plist may carry) all mean
disabled; a disabled budget also skips the daemon's 5s CPU sampler. The var
reaches the daemon two ways: from the shell env for directly-spawned daemons,
or baked into the launchd plist's `EnvironmentVariables` at `daemon start`
time, only when it is set (launchd jobs don't inherit the shell env — re-run
`daemon start` after changing it; a plist written without it gets the
default).

**`daemon gc` also prunes the authority registry** (`~/.local/state/nestweaver/authority`,
nw-811). Every database scope ever locked leaves one lock record there, so test
and scratch databases grew it past 120k entries. gc removes records whose
database, publication root or operation journal is gone, and empty pre-nw-811
records that are older than 24h, unheld, and match no live database named by a
daemon boot log or `--db`. It never removes a record some process holds.
`daemon gc --dry-run` previews every sweep (launch agents on macOS, daemon
directories, authority registry) from the same plan the real run executes and
changes nothing. The directory and launch-agent previews take no lock, so an
instance only a pidfile lock can decide prints as "would remove unless locked";
the registry preview still try-locks each candidate record. The real run
re-checks spawn admission and ownership per instance before deleting, and
re-reads each plist before `bootout` (an unreadable plist is left alone).
`daemon gc --db X` limits the prune to records whose scope belongs to X and
leaves legacy records alone; without `--db` the whole registry is swept. A
registry the sweep refuses (a non-private root) is a warning, and gc still
exits 0 when its other sweeps succeeded. See
`docs/architecture/filesystem-authority.md`.

**The daemon is the sole writer to the DB file.** Never run `sqlite3` or other
tools against the DB while the daemon is running. Bypassing the daemon risks
WAL corruption from concurrent access. If you see "database locked" errors,
stop the daemon (`nestweaver daemon stop`) rather than using `--no-daemon`.

Daemon bypass is **CI-only**. Standard development and distributed artifacts
cannot honor it. The internal `ci-direct-tests` artifact requires both an
explicit `NESTWEAVER_ALLOW_NO_DAEMON=1` permit and a GitHub Actions runner
context (`GITHUB_ACTIONS=true` plus `RUNNER_TEMP`, `RUNNER_OS`, and
`GITHUB_RUN_ID`); it is never a local testing or operator recovery option. Do
not set CI locally to reproduce direct-store CI tests. Local database fixtures
must start a unique isolated daemon first, and bootstrap/index through it. The
legacy `daemon_test` and `parity_test` targets remain CI-only until their
direct-store legs migrate. Use `tests/release_daemon_test.rs` for standard
daemon acceptance coverage. See `docs/testing/release-daemon-fixtures.md` for
the standalone fixture command.

## Environment variables (operator-facing)

Timeouts and tuning an operator may actually need. Every one of these is named
by an error message the tool can print, so they belong somewhere findable.

| Variable | Default | Purpose |
|----------|---------|---------|
| `NESTWEAVER_DAEMON_BOOT_TIMEOUT_SECS` | 30 | How long a client waits for the daemon to bind its socket. Raise it on a slow cold start; the boot-failure message names it. Boot phase timings (`boot_ms`, `store_open_ms`, `extension_reconcile_ms`, `unattributed_ms`) are logged at bind so a slow boot is diagnosable rather than guessed at. |
| `NESTWEAVER_INDEX_TIMEOUT_SECS` | 1800 | Overall ceiling for one IndexRepo (default 1800). IndexVault (`brain add`, a full `brain refresh`) has no ceiling unless this is set explicitly. When set, it applies to both, and the clock counts time queued on the write gate. On expiry the daemon requests cancellation and reports a non-terminal warning naming this variable. Cancellation is COOPERATIVE and only observed up to the pre-write boundary, so the final stream event says whether the run aborted before writing or committed anyway (committed-after-cancellation names `index --force` as the repair). An IndexVault cancelled or timed out while queued stops before writing anything; one already writing completes. On macOS launchd gives the daemon no shell environment, so `daemon start` (and `daemon restart`) bakes a valid value set in its shell into the launch agent plist; run `daemon start` again after changing or unsetting it (see `docs/guide/daemon-shutdown.md`). |
| `NESTWEAVER_DRAIN_TIMEOUT_SECS` | 660 | Drain ceiling for BOTH shutdown routes — the gRPC `Shutdown` RPC (`daemon restart`) and SIGTERM (`daemon stop`), which share one drain. With an in-flight write OR a genuinely running index job (the drain reads the worker pool's own in-flight counter, not the `indexing_active` flag) it is NOT a deadline: the daemon cannot abort either, so past this point it keeps waiting, keeps serving most reads (`embed`/`plan_embed` excepted — they take the write gate), logs the in-flight count, and names `daemon stop --force` / `kill -9` as the escapes. With only a STUCK `indexing_active` flag (set, but no worker job in flight) nothing is waited on: the drain exits promptly (nw-830), because that flag cannot clear once the worker pool is drained with a non-empty queue. Also derives `NESTWEAVER_STOP_GRACE_SECS`, the launchd plist's `ExitTimeOut` (ceiling + 60 — deliberately later than the stop grace, so the CLI gives up watching before launchd kills), and the client's owner-release wait (ceiling + 5s). |
| `NESTWEAVER_STOP_GRACE_SECS` | drain ceiling + 30 (690) | How long `daemon stop` waits for the daemon to exit. This is NOT a kill deadline: when it expires with the daemon still draining, `daemon stop` re-probes the socket, reports what it observed, leaves the daemon running, and exits non-zero. It does not SIGKILL — see the daemon-architecture section for why an automatic escalation was the defect. Listeners stay up for the whole window in a write drain (and in a genuinely-running-index drain), so waiting is not an outage (individual reads can still stall for seconds while a write commits). `daemon stop --force` ignores this variable and uses a short fixed 10s window before SIGKILL, abandoning any in-flight write. |
| `NESTWEAVER_INDEX_CPU_PERCENT` | disabled | Opt-in index CPU budget (nw-814): average percent of one core over a rolling 180s window of the daemon's process CPU. `1`–`40` enable it (40 = 72s per 180s, the maximum; `1`–`11` are raised to `12` = 21.6s, the smallest budget with room beyond the 20s write reserve); unset, `0`, `41`–`99` and `>=100` leave it off. macOS does not kill the daemon for CPU use, so this is not needed for stability. See the throttling note above and the launchd note below. |
| `NESTWEAVER_ALLOW_NO_DAEMON` | unset | CI-only explicit permit. Requires the unpublished internal CI test artifact and a GitHub Actions runner context. Standard artifacts ignore bypass requests; never use for local tests or recovery. |
| `NESTWEAVER_UI_ALLOWED_HOSTS` | unset | Comma-separated extra hostnames admitted by the local UI for a deliberate reverse proxy. Requests otherwise require a loopback Host (`localhost`, `127.0.0.1`, or `[::1]`); an Origin, when present, must match Host. Configure the proxy to forward the browser's Host unchanged. |
| `NESTWEAVER_SOCK_FALLBACK_DIR` | `/tmp/nw-sock-<uid>` | Root of the /tmp socket-fallback tree (used when the runtime socket path would exceed the 104-byte `sun_path` limit). Test support: daemon, client, and `daemon gc` all read it, so a test points every one of them at one scratch directory and never sweeps the operator's real fallback root. Not for normal use. |
| `NESTWEAVER_AUTHORITY_DIR` | account registry | Test support, DEBUG BUILDS ONLY: absolute path of the authority registry (nw-811), honoured only for a scope under the system temp dir (`std::env::temp_dir()`, `/tmp`; on macOS `/private/var/folders`, `/private/tmp`). `.cargo/config.toml` points it at `target/test-authority` for everything cargo runs, so tempdir test databases stop growing `~/.local/state/nestweaver/authority`. A real database always uses the account registry, even under `cargo run`, so a `cargo run` CLI and the launchd daemon (or two worktrees) still exclude each other on it. Release binaries ignore it entirely, so `cargo test --release` still writes tempdir records to the account registry; `daemon gc` reclaims them once their scope is gone. |
| `NESTWEAVER_LBUG_MAX_THREADS` | 1 | Engine thread-pool size. `1` closes the nw-073 eviction-vs-read race; raise only if you measure a query-latency cost. |
| `NESTWEAVER_LBUG_BUFFER_POOL_BYTES` | auto | Buffer pool size. A larger pool avoids eviction when the working set fits. |
| `NESTWEAVER_LBUG_AUTO_CHECKPOINT` | on | `0`/`false`/`off` defers WAL-size-triggered checkpoints. Mandatory checkpoints at bulk COPY commit still run because copied rows have no WAL redo records (nw-issues.10). |
| `NESTWEAVER_LBUG_MAX_DB_SIZE` | engine default | Max database size in bytes. Also bounds the VIRTUAL ADDRESS RESERVATION each open takes, so a smaller value allows more concurrent opens — lbug's own test config bounds it for exactly that reason. `.cargo/config.toml` pins 16 GiB for anything cargo runs, because the suite opens dozens of stores at default parallelism and exhausted address space, failing unrelated tests with an mmap error (nw-137). Raise it for a brain approaching the bound. |
| `NESTWEAVER_RPC_TIMEOUT_SECS` | 300 | Client-side ceiling on a daemon RPC; `0` disables. `--max-millis` is enforced SERVER-side and does not bound the client's wall clock, so without this a daemon that accepted the connection and then stopped answering parked the CLI indefinitely (nw-162). With `--max-millis` the ceiling is that budget plus a transport margin. |
| `NESTWEAVER_INDEX_PUBLICATION_WAIT_MS` | 3000 | How long a ranked query waits out an in-flight index publication before failing closed. Named in the error message itself, so it must be discoverable here. Scoped to the publications that still fail closed — a full `index` window, and any marker that cannot be attributed to a live writer. A live `"brain watcher batch"` publication no longer makes a ranked query wait at all: it answers immediately, with disclosure. See the `<db>.index-dirty` sidecar bullet. |
| `NESTWEAVER_METADATA_WRITE_WAIT_SECS` | 15 | How long `set_extension` / `unset_extension` / `forget_interaction` (MCP and CLI) wait for the daemon write lock before answering `RESOURCE_EXHAUSTED` "busy, retry" with nw-error-code `write-busy`; `0` refuses at once when busy, max 3600. The lock is held for a whole index, so an unbounded wait parked the caller (and, on an MCP session, every later call) for the index's duration. A request cancelled while still waiting is never applied. Named in the busy message. |
| `NESTWEAVER_CRASH_REPORT_DIRS` | platform | Extra directories scanned by `diagnostics capabilities` for nw-073 crash recurrence. |
| `NESTWEAVER_GIT_CLONE_TIMEOUT_SECS` / `NESTWEAVER_GIT_NET_TIMEOUT_SECS` | — | Bounds on git clone / network operations during pull. |

An unparsable or out-of-range value for a numeric variable above is ignored
and the default used, with a one-time warning naming the variable (it used to
be silent). An empty `NESTWEAVER_DB=` counts as unset.

Server mode additionally reads `NESTWEAVER_BIND`, `NESTWEAVER_TOKEN`,
`NESTWEAVER_ADMIN_TOKEN`, `NESTWEAVER_UPSTREAM`, and
`NESTWEAVER_WEBHOOK_SECRET` / `NESTWEAVER_WEBHOOK_SECRET_OLD` (rotation).

### Instance-config keys in the same class

One TOML key belongs in the same place, for the same reason — the daemon
discloses it by name in `brain_status` text, so an operator who reads that
message needs somewhere to look it up.

| Key | Default | Purpose |
|-----|---------|---------|
| `[embedding] auto_repair_cache` | `true` | Bounded background repair of a MISSING local model cache (nw-484). Opt-OUT, not opt-in, and the scope is what makes that safe: it only ever re-fetches the model the DB's own VERIFIED persisted identity already names, and only when the boot load failed with a typed missing-artifact cause. It is never a first-time download — those stay operator-initiated — and it is skipped outright when an external embedding backend is configured, since there is no local cache to repair. Bounded: at most 5 attempts, the first immediate and the rest after 30s / 2m / 8m / 30m, each independently jittered ±20%, stopping early on a permanently-failing error (404/401, repo or entry not found). Anything not positively identified as permanent is treated as transient, so an unrecognised error keeps the bounded schedule rather than going quiet after one try. Present only in builds with the `embed` feature. |

**nw-484 changed the recovery story for a missing model cache; older guidance
to restart the daemon after `nestweaver embed` is wrong for that case.**
`nestweaver embed` now recovers a missing local model cache in ONE call — it
seeds the artifacts off the write gate on a dedicated thread, then hands the
load to `run_server`'s main `block_on` loop over a channel and awaits the
reply, because candle's Metal path needs the process main thread and an RPC
handler runs on a tokio worker. No stop, no restart, no second invocation.
What has NOT changed: **daemon startup remains cache-only.** The boot load and
the main-thread reload loop never download; only `embed`/`plan_embed` and the
bounded auto-repair above may fetch bytes, which is precisely what keeps a
cold boot from blocking on the network.

While a seed is in flight the embedding state reads `"seeding"`, which takes
precedence over EVERY other state including `ready`. That precedence is the
point: during the production incident `ready` was the truth about the model
and not about the daemon, and a stale `EmbeddingRuntimeStatus` may still read
`failed` from a previous attempt or `loading` on a first-boot repair — bytes
moving is the ground truth, not the snapshot. `"seeding"` is neither `ready`
nor `embedding`, so it already falls into `disclose_semantic_degradation`'s
degraded branch and yields `degraded_components: ["semantic"]` with no new
state added to that function.

## macOS App (preferred on Mac)

On macOS, prefer the native `.app` bundle over the CLI daemon. It provides:
- Menubar status icon for quick access to the web UI
- Metal GPU acceleration (GUI session context required for MTLCompilerService)
- Automatic daemon lifecycle with crash recovery
- Daemon coexistence — detects running daemons and connects instead of duplicating

```sh
# Build and launch
bash app/build.sh
open target/release/NestWeaver.app

# NestWeaver.app is source-build-only until a release job publishes a .app or DMG.
```

The web UI defaults to port 3000 (`nestweaver ui`); the macOS .app uses 9377. The app is menubar-only (no Dock icon).

When helping users install on macOS, recommend the `.app` bundle first. Fall back to `nestweaver daemon start` only for headless/CI environments.

## Run

```sh
# Index a repo and query it
nestweaver index                         # auto-detects repo root from .git
nestweaver index --repo ./testdata/js    # explicit repo path
nestweaver index --repo ./client --name my-client  # explicit repo name for multi-repo setups
nestweaver index --stats                 # show timing and statistics after indexing
nestweaver watch                         # live re-indexing via filesystem watcher with debouncing
nestweaver watch ./my-project            # watch a specific directory
nestweaver context greet                 # task-focused subgraph via PPR
nestweaver context greet --intent find-definition          # intent-tuned PPR
nestweaver context greet --limit 20                        # cap connected nodes
nestweaver context simple.js             # seed from all symbols in a file (repo-relative path)
nestweaver search "greet"
nestweaver symbol "greet" --json
nestweaver impact "greet" --depth 3
nestweaver impact "fetchRegions" --repo my-service  # filter impact to a specific repo
nestweaver repo-map --token-budget 2000
nestweaver summary --level symbol        # hierarchical code summaries (symbol/file/cluster)

# Graph analysis
nestweaver hubs                          # most connected hub nodes (degree centrality + PageRank)
nestweaver bridges                       # architectural chokepoints (betweenness centrality)
nestweaver clusters                      # functional communities (adaptive resolution: 0.3 for >10K symbols, 0.5 default)
nestweaver pr-impact                     # PR blast radius with risk scoring (Low/Medium/High; Unknown when a changed file was not assessed)
nestweaver pr-impact --sarif             # SARIF 2.1.0 for GitHub code scanning / VS Code SARIF viewer
nestweaver pr-impact --strict            # exit 2 on a contract-verified breaking change (advisory by default)
nestweaver affected-tests --base-ref main  # tiered regression-test selection for a diff
nestweaver rts-eval record-truth --sha X --failed-test-files a.test.ts  # CI reports full-suite outcome
nestweaver rts-eval report               # measured recall/breadth of past selections (nw-037 loop)
nestweaver dead-code                     # REVIEW AID, not a deletion list — measured 0/15 top-15 precision on Rust, poor on C++
#                                        REFUSES (exit 2) on a resolver-generation-stale graph — see the sidecar bullet
#   MANIFEST ENTRY FILES REACH EVERY ROUTE (nw-512). Through 10.0.3 the
#   `<db>.manifests.json` entry files were loaded ONLY on the `--no-daemon`
#   bypass; `tool_dead_code` called a variant that hard-codes an empty
#   manifest map, so the default CLI, MCP direct and MCP-via-daemon all walked
#   with no manifest roots and reported live code dead. Both call sites now
#   share one loader. Entry files are matched per REPO (nw-497) — a flat path
#   list let `index.js` in repo A root a same-path file in repo B.
#   A manifest sidecar that cannot be READ is now disclosed rather than
#   silently dropped (nw-500): `coverage` reads "degraded" and
#   `manifest_load_error` names the cause, on every route, and the CLI prints
#   it before any count. An ABSENT sidecar is normal and stays silent; only a
#   corrupt one discloses. This matters in one direction: losing entry files
#   moves LIVE symbols onto the unreachable list, the same unrecoverable
#   direction that makes this command refuse outright on a stale resolver.
#   That 0/15 figure predates the generation-6 entry-point work (bash/Python/
#   Swift rooting, bash `trap` handlers, monorepo package.json entries). Those
#   add reachability ROOTS, which can only remove symbols from the unreachable
#   set, so the measured precision is stale and should be RE-MEASURED before
#   anyone quotes it — it is not a number to assume got worse, or better.
#   Three behaviours worth knowing before reading the output (nw-489/nw-444):
#   - A Rust `impl` block (`SymbolKind::Extension`) is reachable when ANY of
#     its members is. It has no `MEMBER_OF` edge to reach it by — `index.rs`'s
#     `container_kinds` excludes `Extension` deliberately, since an impl
#     block's symbol name is only the type's name and several impl blocks of
#     one type cannot be told apart by it — so reachability propagates by SPAN
#     CONTAINMENT over the container's own line range instead, which IS unique
#     per block. A sibling impl block of the same type, with a disjoint span,
#     stays dead on its own merits.
#   - A dead impl block now SUPPRESSES ITS OWN `Method` members rather than
#     listing them again beside it. Associated `Constant`s still surface: the
#     suppression is gated on `Method`, and a dead constant is a genuine,
#     separately-actionable finding. The suppression is computed before any
#     `--repo` scoping, so a filter can never un-suppress a method.
#   - Results are ordered deterministically with `uid` as the FINAL tie-break
#     (after rank, file path, name). `Vec::sort_by` is stable, so without it
#     two symbols tied on every visible field ordered by store iteration —
#     which decides WHICH ROWS SURVIVE `--limit`, and made the truncated list
#     non-reproducible across runs.
#   One honest limit: bash `trap` resolution is SAME-FILE ONLY. A handler
#   defined in a `source`d file and registered by a `trap` in the sourcing
#   script is not promoted, and shows as unreachable.

# Export
nestweaver export --format cypher        # graph export (cypher, graphml, mermaid)
nestweaver export --format msgpack       # graph snapshot for WASM engine

# Markdown brain. With no --instance and no --config, the instance id is the literal "default".
# Pass --config (or --instance) so a vault is not split from the instance that owns the repos.
nestweaver brain add ~/Documents/Obsidian/MyVault --config ./instance.toml
nestweaver brain add ~/vault --config ./instance.toml  # uses config's instance_id and db field
nestweaver brain search "architecture"   # searches code symbols AND vault notes
nestweaver brain context "MyProject"     # unified code + notes context
nestweaver brain status                  # vault counts, per-vault staleness
nestweaver brain stale-check             # compare indexed SHAs against git HEAD
nestweaver brain stale-check --json      # JSON output
nestweaver brain watch ~/notes --refresh-wiki-hours 6 --config ./instance.toml  # periodic wiki refresh
nestweaver brain diff my-service         # files added/modified/deleted since the repo's indexed SHA, plus affected symbols
nestweaver brain diff my-service --since-sha abc123 --limit 200 --json
#   --limit is 1-1000, default 50 — the same bound the MCP brain_diff schema
#   declares, because this is its read-only CLI twin, not a second
#   implementation. LOCAL REPOS ONLY: there is no remote fetch behind it.

# Vault notes
nestweaver note get "Architecture Overview"          # full markdown body + frontmatter, heading outline, section count
nestweaver note get note:vault:Notes:abc123 --json   # a `note:` UID resolves as well as a title
#   Read-only CLI twin of the MCP `note_get` tool. Accepts either a `note:` UID
#   or a note title, and exits 2 (not found) on a miss rather than printing an
#   empty note — so a script can branch on the miss instead of parsing output.

# Projects
nestweaver list-projects --config ./nestweaver-instance.toml
nestweaver project-context "my-project" --token-budget 5000
nestweaver materialize-projects --config ./nestweaver-instance.toml
nestweaver detect-implicit-projects --vault ~/Documents/Obsidian/MyVault

# Multi-repo / instance config
nestweaver suggest-links --db ./all.lbug
nestweaver list-links --config ./nestweaver-instance.toml --db ./main.lbug
nestweaver list-features --config ./nestweaver-instance.toml
nestweaver context --feature device-pairing --config ./nestweaver-instance.toml --db ./all.lbug
nestweaver instance merge --from default --to my-instance  # fix misconfigured instance_ids

# Recency-aware retrieval
nestweaver brain context "status" --since 2026-05-20T00:00:00Z       # only recent notes
nestweaver brain context "project" --recency-weight 0.7               # boost recent content

# Auto-setup for AI tools (16 supported)
# Claude Code, Cursor, Codex, Windsurf, JetBrains, VS Code,
# Gemini CLI, GitHub Copilot CLI, Aider, Kiro, Continue.dev,
# Cline, OpenCode, Trae, Devin, Hermes
nestweaver setup                                                      # auto-detect and configure all
nestweaver setup claude-code                                           # configure specific tool

# Generate tool-specific instruction files
nestweaver generate-guide --format skill                              # Claude Code skill (SKILL.md)
nestweaver generate-guide --format cursor-rule                        # Cursor .mdc rule
nestweaver generate-guide --format agents-md                          # Codex AGENTS.md
nestweaver generate-guide --format claude-md                          # Claude Code CLAUDE.md

# Shell completions
nestweaver completions bash              # also: zsh, fish, powershell

# Interaction memory (opt-in, improves ranking over time)
nestweaver mcp --track-interactions --db ./nestweaver.lbug    # enable usage tracking
nestweaver interactions status --db ./nestweaver.lbug          # show memory stats
nestweaver interactions clear --db ./nestweaver.lbug           # wipe interaction data
nestweaver interactions forget <uid> --db ./nestweaver.lbug    # drop one node's memory, keep the rest
nestweaver extensions list --db ./nestweaver.lbug              # read back what agents wrote via set_extension
nestweaver extensions unset <uid> <key>                         # remove one extension property from one node
nestweaver extensions unset --uid-digest <hex> <key>            # same, for a legacy uid over 1 KiB (`extensions list` prints its digest)

# MCP server (43 tools; 36 in direct read-only mode; 6 with --lite, e.g. for Cursor).
# The count is derivable, not typed: `all_tool_schemas_undecorated()` in
# crates/nestweaver-mcp/src/tools.rs is the registry, and
# tools::tool_doc_tests::all_tools_have_doc_categories asserts the doc table
# covers exactly tool_list(false)["tools"].len(). Read it back with tools/list
# rather than restating it.
# The 43 - 36 gap is the 7 MUTATING tools, which direct read-only mode
# withholds. That list is derivable too, and for the same reason: the
# `mutating_tools!` invocation in crates/nestweaver-mcp/src/http.rs projects
# BOTH `MUTATING_TOOLS` (the single canonical gate, referenced by the HTTP/MCP
# surface and the daemon's gRPC surface alike) and `MUTATING_TOOL_HINTS`, so
# `readOnlyHint`/`destructiveHint` are derived from membership rather than
# hand-written beside it. `unset_extension` is one of the 7 — a count of six
# predates it. Read the annotations back off tools/list rather than trusting
# either number here.
# tools/list WIRE DESCRIPTIONS are authored, about 150 bytes each, in
# `compact_tool_description` (crates/nestweaver-mcp/src/tools.rs): what the tool
# does, its key arguments, and the lookup, owner, miss and cut behaviour that
# applies (`path::name`, `Class::method`, `path::<module>`, `did_you_mean`,
# `module_owners_omitted`/`module_owner_roots`, `body_truncated`,
# `output_budget` cuts, `publication_in_progress`). The catalogue budget
# (`output_budget::CATALOGUE_BYTES`) is 40,000 bytes as of 12.1.1, up from
# 32,000, reversing the 2026-10-06 nw-token-budget decision to keep 55-byte
# summaries: agents choose tools from these descriptions alone, so the new
# lookup and owner behaviour must be discoverable there. The server
# `instructions` stay under 2 KB, the size clients truncate at.
# The exact size is pinned by a ratchet test; the wire suffix is ` _meta.stale_repos=federation lag.`
# (the stale_check pointer lives in the server instructions).
nestweaver mcp --db ./nestweaver.lbug
nestweaver mcp --lite --db ./nestweaver.lbug                          # 6 core tools only
# --tools takes exact, case-sensitive REGISTRY names, not CLI verb names.
# `--tools context,search,symbol` is rejected at startup: those are CLI
# subcommands, not tools.
nestweaver mcp --tools brain_context,brain_search,read_symbols --db ./nestweaver.lbug

# Instance config: external MCP servers with timeout
# [[mcp_servers]]
# name = "wiki-mcp"
# command = "wiki-mcp"
# timeout_secs = 60  # default 30

# Web UI
nestweaver ui --db ./nestweaver.lbug --port 8080
nestweaver ui --watch                    # live re-indexing via filesystem watcher
# Append ?engine=wasm to load a WASM graph snapshot. Queries, including PPR, run on the server.
# Build with --remap-path-prefix so the build machine's home path (and the
# username in .cargo/registry panic-location strings) is NOT baked into the
# committed .wasm artifact:
#   RUSTFLAGS="--remap-path-prefix=$HOME=/build" \
#     wasm-pack build crates/nestweaver-wasm --target web \
#       --out-dir ../../crates/nestweaver-web/frontend/src/wasm

# Web API endpoints (when ui is running)
# GET  /api/v1/version          → {"graph_generation": N, "pagerank_generation": N}
# GET  /api/v1/snapshot.msgpack → MessagePack-encoded graph (X-Graph-Generation header)
# GET  /api/v1/events           → SSE stream (pagerank:recomputed, full_refresh)

# Global flags: --stats, --quiet, --verbose, --no-color, --plain
```

Default database: `./nestweaver.lbug`. Override with `--db <path>` or `NESTWEAVER_DB` env var.

Sidecar files written alongside the database:
- `<db>.pagerank.json` — PageRank score cache (computed and saved at index time on a full re-index and on incremental updates, loaded on open; a single-flight lazy compute is the fallback for DBs indexed before this or with no sidecar yet, and it persists what it computes). A publication that changes only note→code links or project memberships (code-link reconciliation) keeps a warm code-only cache in memory, since those edges are not in code-only PageRank; it removes the generation-bound sidecar and, once its marker retires, re-saves the warm cache at the new generation
- `<db>.manifests.json` — parsed manifest data (package.json, go.mod, Cargo.toml, pyproject.toml, requirements.txt, composer.json, Gemfile, pubspec.yaml, Package.swift, *.csproj, build.gradle.kts, CMakeLists.txt). Every recognised root manifest contributes: the first in display precedence supplies `package_name`, the others' names go to `additional_package_names`, and `suggest-links` unions their dependencies and matches against all of those names. `package.json` `exports` targets with one `*` are stored as `entry_patterns` and expanded by `dead-code` against indexed Node-loadable files (js, cjs, mjs, ts, tsx, jsx, mts, cts); a directory target (`"main": "lib/"`) contributes its `index.*` candidates; `null` exclusions and `imports` are not honoured. The algorithm fingerprint stays `nestweaver-repo-manifest-v2` for additive fields: a sidecar from an older producer version is rebuilt by daemon recovery or a staged publication, not by a plain local index, and until then `dead-code` omits manifest roots and says so (`manifest_load_error`)
- `<db>.filemeta.json` — per-file mtime/size/hash cache for tiered change detection (skips unchanged files on re-index). **v3**: the mtime is NANOSECONDS, not seconds — truncating to seconds made same-second edits permanently invisible. Versioned in lockstep with `resolution_cache::CACHE_VERSION`; a stale version is discarded, costing one full re-index rather than risking a mis-classification
- `<db>.summaries.json` — hierarchical code summaries cache (symbol/file/cluster levels)
- `<db>.tantivy/` — BM25 full-text search index for notes and sections
- `<db>.clusters.json` — community/cluster detection output; records the `graph_generation` it was computed at, and `clusters` recomputes when the graph has moved on (nw-646). Cluster ids run by size descending, then lowest member uid, so they are reproducible for the same store regardless of index order. `hubs`/`bridges` (`clusters_stale`, `clusters_sidecar_generation`), `blast-radius`/`detect-changes` (informational `clusters-stale` note) and `cluster <id>` (`stale`) disclose a sidecar from another generation and keep its stored ids
- `<db>.vault-registrations.json` — the vaults this database has published, kept outside the graph so a WAL move-aside that drops the vault graph can be disclosed by `brain status` / `brain list` with the `brain add` remedy (nw-587). Deliberately not archived by `backup` (it is evidence about the live DB, not state to restore)
- `<db>.extensions.json` — user-defined extension properties on nodes
- `<db>.aliases.json` — taxonomy alias mappings from vault files
- `<db>.interactions.json` — agent interaction memory (query patterns, access frequency, follow-up signals)
- `<db>.perspectives.json` — saved web UI perspectives (web crate only)
- `<db>.cache` — MCP response cache (binary: MessagePack + ZSTD; falls back to legacy JSON on read). Every entry also records the response-SHAPE version of the binary that wrote it (derived by `nestweaver-mcp/build.rs` from the shape-relevant crate sources). Foreign-shape entries are dropped at open and refused on lookup, so a release that adds a response field cannot serve the old shape from cache across an upgrade. The digest is deliberately over-broad: a comment-only edit in a hashed crate also invalidates the cache, costing one recompute
- `<db>.parsed_cache.bin` — Cached parse results (symbols, references, type bindings) keyed by content hash, for skipping re-parsing unchanged files. Parsed-cache version 7 reparses earlier records so JS/TS files gain the nested-function `HoistedDeclaration` scopes (nw-787); version 6 reparsed earlier records so each JS/TS/Python/PHP file with top-level calls gains its `<module>` owner (nw-113) and picks up the generation-10 JS/TS parser fixes (generators, bare-parameter arrows, `catch`/`for` scoping, import hoisting, `import x = require`, per-grammar `.ts`/`.tsx` type bindings); version 5 added inline Rust module functions, exact receiver-return evidence, CommonJS literal methods and implicit constructor fields
- `<db>.resolution_deps.bin` — Per-file resolution dependency tracker for incremental cross-file resolution
- `<db>.index-dirty` — durable publication marker. Written by the indexing writer with `sync_all` and a fsynced parent directory PRECISELY so it survives process death: while it exists, the canonical `.generation` and `.pagerank.json` sidecars may predate the committed graph. The payload is `{pid}:{nanos}[:{reason}[:{note_paths}]]`. The optional FOURTH `:`-delimited field (nw-475) is a `1`/`0` truncation flag followed by up to `MAX_MARKER_NOTE_PATHS` (20) comma-separated in-flight note paths — `1,a.md,b.md` means "more were in flight than fit; these are the first two". It is additive and BACKWARD COMPATIBLE: the legacy 2-field `{pid}:{nanos}` and 3-field `{pid}:{nanos}:{reason}` payloads still parse, a writer with nothing in flight emits the 2- or 3-field shape byte-for-byte unchanged, and a path containing a literal `,` or `:` degrades only that DIAGNOSTIC list — pid, timestamp and reason are parsed first and independently, so the marker's safety-critical fields are unaffected. Two reason constants: `"cancelled"` (`MARKER_REASON_CANCELLED`, a run that committed after cancellation was requested and left its publication dirty deliberately) and `"brain watcher batch"` (`MARKER_REASON_WATCHER_BATCH`). **Reads are not uniformly failed closed any more.** `GraphStore::index_publication_blocks_ranking` treats a `"brain watcher batch"` marker as non-blocking WHILE THE WRITE LEASE IS STILL HELD, so a ranked read answers through it with disclosure — `publication_in_progress`, `marker_age_s`, `in_flight_note_paths`, `in_flight_note_paths_truncated` (a caller restricted by `[authz]` reads no vault, so for it `in_flight_note_paths` is `[]` and `in_flight_note_paths_withheld` is `true`) — because a watcher batch's window is a debounced set of short per-file critical sections rather than one atomic run, and failing an entire vault's ranked reads closed for the duration of ordinary note editing is not a proportionate answer. A full `index` publication still FAILS CLOSED, and a WEDGED watcher marker still blocks: with no live lease the same marker is indistinguishable from an abandoned publication, so it falls back to blocking. Parsing is three-state by design — absent / present / undeterminable — and an `EACCES`/`EIO` on the sidecar directory reads as permanently dirty (`try_exists().unwrap_or(true)`), because "cannot tell" is not "abandoned" and recovery must never clear a marker it could not read
- `<db>.resolver_generation.json` — per-repo record of which resolver generation built that repo's edges. A repo with no entry predates the record and reads as generation 0. A repo whose recorded generation **differs** from `RESOLVER_GENERATION` is reported as stale by `hubs`/`bridges`, because a resolver fix that changes edge SHAPE cannot repair edges already written — only re-indexing can. **COMPATIBILITY IS AN EXACT MATCH AS OF 9.1.0, NOT A FLOOR.** Through 9.0.5 a repo was stale only when its generation was BELOW `RESOLVER_GENERATION`; it is stale whenever it DIFFERS. Deliberate — a graph written by a NEWER resolver than the running binary understands is exactly as untrustworthy as an older one, and the old comparison silently trusted it. Missing and unreadable generation metadata fail closed the same way (both read as generation 0). TWO CONSEQUENCES TO PLAN FOR. Mixed-version fleets: a developer who upgrades and re-indexes a shared graph makes every repo read as incompatible to colleagues and CI still on the older binary, degrading `affected-tests` to `run-full-suite` and failing `stale-check` with exit 2 until they upgrade too. A stale repo degrades `blast-radius`/`pr-impact`, `detect-changes` and `affected-tests` only when it owns a changed file or is reachable from one through recorded or declared repo links; any other stale repo is disclosed in a `resolver-generation-stale-unrelated` warning and left out of `resolver_stale_repos`. **`RESOLVER_GENERATION` is 34** (`crates/nestweaver-engine/src/resolver_generation.rs` carries the per-generation rationale; see "Current resolver upgrade"); every graph built by an earlier release must be re-indexed before rankings, `MEMBER_OF` edges and C++ `IMPORTS` edges are correct. Generations 1-4 changed EDGE shape (nw-103 import fan-out; nw-308/327 and nw-323/324 receiver-gate and TS/JS specifier resolution; nw-349/330/340 degenerate function spans and the `Class`→`Extension` reclassification; nw-352/356/351/349/364 `.h` dispatched to the C++ grammar, C-family `MEMBER_OF`, C++ `#include` and Rust attribute references). Generation 5 (nw-441) was the first to turn on PERSISTED PER-SYMBOL COLUMNS instead: `vue.rs`/`svelte.rs`/`astro.rs` hardcoded `is_entry_point: false` and never called `detect_entry_point`. Generation 6 is the same persisted-column shape, five times over — `is_entry_point`/`entry_point_kind` are read straight off disk by `dead-code`, `process.rs` and `ranking.rs` rather than re-derived, so a symbol in an already-indexed graph keeps `false` forever no matter which binary asks: **nw-435** roots bash and Python top-level calls (a call with no enclosing `function_definition` — and for Python no enclosing `lambda` — promotes its same-file `Function` callee to `Main`), which is the dominant real-world bash idiom and previously left every function in a bare-statement script walked as dead; **nw-356** re-anchors error-recovered, macro-prefixed C++ `declaration` spans (changing their `(repo, path, name, start_line)` UIDs, and therefore every CALLS/`MEMBER_OF` edge endpoint pointing at one) and reclassifies the C++ most-vexing-parse struct-typed local from a spurious `Function` to `Variable`, which can never be a CALLS target; **nw-490** extends nw-435's mechanism to Swift, gated to `main.swift` or a shebang first line — the only Swift files whose top-level statements execute directly — and widens the promoted-kind gate to `SymbolKind::Class` there, because Swift mints classes/structs/enums/actors alike as `Class` and a bare top-level call can be an implicit constructor call; **nw-491** teaches `queries/bash.scm` to capture a command's ARGUMENTS, so `trap cleanup EXIT` finally references `cleanup` rather than the literal word `trap`, promoting the handler to `EventListener` (not `Main` — a trap fires on an external OS signal, so it must stay out of `process.rs`'s `{dir}::main` bucket). Folded into the same bump: `package.json` entry-point discovery now runs at ANY DEPTH rather than the repo root alone, so a monorepo's `packages/*/package.json` contributes its own entry points, each rebased against the manifest's own directory, and `browser` joins `main`/`bin`/`exports` as an entry file when its value is a string (the object form is still ignored). That has the same on-disk staleness shape as the other four, one artefact over: this entry set is not the per-symbol `is_entry_point` column but the `<db>.manifests.json` sidecar, which `dead-code` reads at query time and ORs with each symbol's persisted column to build its seed set. Either way a repo indexed before the fix keeps the old root-only, unrebased list forever and only `--force` rewrites it — which is why one bump covers all five rather than each taking its own. Generation 7 (nw-687) adds CALLS/definition edges for CommonJS `module.exports.X`/`exports.X` function definitions in JS/TS, missing entirely from a graph indexed before the fix, so `dead-code` reports their live callees as unreachable until re-indexed. Generation 8 (nw-688) renames JS/TS test-runner blocks to `<runner> <title>` (`describe getTier`) so a title no longer shadows the real definition, restricts the `require()` import rule to `require`, and stops name-matched `CROSS_REPO_LINK` hints for calls bound from npm packages. Generation 9 replaces first-symbol/file-level import proxies with actual binding users, corrects receiver/export resolution and distinguishes exported visibility from executable entry-point evidence. Graphs indexed at generation 8 require `nestweaver index --repo <path> --force` for each repo. Generation 10 (nw-113) restricts a block-scoped JS/TS callable to its block, gives a JS/TS/Python/PHP file's top-level calls a per-file `<module>` owner (a caller-only `Module` symbol, a process only when it has outgoing CALLS), and folds in the JS/TS parser and scoping fixes listed in `resolver_generation.rs` (nw-791, nw-800, nw-801, nw-803, nw-805). Graphs indexed at generation 9 need the same forced re-index. Generation 11 (nw-787, nw-789) scopes a nested JS/TS `function` declaration to its enclosing function body (in strict code, its block) through a parser `HoistedDeclaration` reference, never binds a bare JS/TS call to a same-file or sibling-file method or accessor, scopes a Python `def` nested in a function to that function, and attaches a nested class's members to that class by span; a generation-9 or generation-10 graph needs the same forced re-index. Generation 12 resolves imports by package rather than by file name — Go through `go.mod`/`go.work`/local `replace` to every non-test file of the package, Python relative and aliased submodule imports and `__init__` re-exports, Kotlin/Java through the declared package with JLS precedence (single-type import, then same-package type, then on-demand import) — and folds in call resolution: methods on a call or `new` receiver resolve through the declared return type (an untyped receiver links only to a repository-unique method name, and only when every step of the receiver chain has a repository return type — declared, or a plain `return Name(..)`/`new Name(..)`/`cls(..)` — that is the method's owner or a subtype, so library types such as `Optional`, `List` and `Promise` never link), `new Foo()` links the class in Java/C#/PHP/C++/Scala/Groovy/Dart, Rust trait default methods and turbofish calls resolve, a bare TS/JS `@decorator` references its function, Go methods carry their receiver type and every Go build variant except `//go:build ignore` files is a callee, duplicate JS/TS `this.x =` properties collapse, and a bodiless Rust `mod x;` no longer owns the lines below it (parsed cache 8). Every graph built before it needs `index --force` once per repo. **`stale-check` consults this sidecar as of 9.0.0** — a repo whose generation differs from `RESOLVER_GENERATION` reports `status: "outdated_resolver"`, `resolver_stale: true`, `needs_reindex: true`, and the command exits 2 (through 8.x its ladder was SHA-vs-HEAD only and a generation-3 graph exited 0). The remedy needs `--force`: a generation-stale repo is at HEAD with nothing modified, so plain `nestweaver index --repo <path>` takes the incremental path and writes nothing. Through the daemon that plain run says so: its `Done` line ends with the shell-quoted `nestweaver index --repo <path> --force` repair (the exit status is unchanged). `hubs`, `bridges`, `repo-map`, `ranking rank` and `summary --level hub` disclose it too (`rankings_stale` / `stale_repos`). **`dead-code` REFUSES as of 9.0.0** on every route (CLI direct, CLI daemon, `--json`, MCP `dead_code`): it returns `refused: true` with `reason: "outdated_resolver"`, a `remedies` array of ready-to-run `nestweaver index --repo <path> --force` commands, and NO `unreachable_symbols` key, and the CLI exits 2. It refuses rather than disclosing because a missing edge can mark live code unreachable. The output is a review list, never a deletion list. The response cache is salted with this sidecar (`resolver_generation_cache_salt`) so a pre-bump list cannot be replayed past the bump. It is salted with the `<db>.manifests.json` sidecar too (`manifest_sidecar_cache_salt`), for the same reason and a different input: manifest entry files are an INPUT to the dead-code answer but are covered by neither `graph_generation` (the graph) nor `whole_db_scope_digest` (parsed files), so without that salt a corrupt or externally-edited `package.json` could be papered over by a cached clean result. An absent manifest sidecar hashes to 0, so entries written before the salt existed still hit. `blast-radius` degrades and `affected-tests` refuses on a resolver-stale graph, so they disclose it. `clusters`, `cluster <id>`, `context`, `symbol`, `summary --level file` and `--level cluster`, `flow-trace`, and direct `impact` disclose resolver staleness. `generate-guide` and the web UI still have disclosure gaps. Vaults are not `Repo` nodes and carry no generation

Go slice range receiver inference uses ephemeral collection/element evidence
and exact lexical declarations, including the resolved callee's file for factory
return types. Resolver generation **15** adds persisted `CALLS` edges for inferred `var`
collections, parenthesized range sources and single named factory results;
existing repositories require `nestweaver index --repo <path> --force`.
Parsed cache **10** reparses unchanged declarations for canonical single result
AST types and complete multi-name `var`/`const`/parameter shadow guards.

## Architecture

Cargo workspace with 15 crates + root binary:

```
nestweaver/                     # CLI entry point (src/main.rs)
crates/
  nestweaver-schema/            # node/edge types, UIDs, confidence scoring, schema versioning
  nestweaver-parser/            # Tree-sitter + regex parsing for 32 languages
  nestweaver-resolver/          # cross-file import resolution with confidence scoring
  nestweaver-store/             # LadybugDB graph store, PageRank, hybrid search (BM25 + vector)
  nestweaver-storage/           # pluggable snapshot storage backends (local, S3, GitLab)
  nestweaver-engine/            # indexing pipeline, query dispatch, config, registry, snapshots, LLM pipelines
  nestweaver-algorithms/        # pure-compute graph algorithms (PPR, impact BFS) — WASM-compatible
  nestweaver-embed/             # local embedding models (candle; Metal GPU on macOS) for vector search
  nestweaver-proto/             # gRPC protobuf definitions and generated Rust types
  nestweaver-federation/        # federation coordinator: upstream routing, health/ejection, two-tier merge, staleness (leaf; used by client + daemon-mode mcp)
  nestweaver-daemon/            # background daemon process for persistent graph serving
  nestweaver-client/            # gRPC client for daemon communication
  nestweaver-mcp/               # optional MCP wrapper (feature-gated, delegates to engine)
  nestweaver-web/               # web UI (Three.js/R3F + Axum API) with GPU-accelerated graph rendering
  nestweaver-wasm/              # browser-side WASM module wrapping nestweaver-algorithms
```

### Edge types and weighting

The main coupling edges are **CALLS** (1.0, including JSX `<Component />` usage), **EXTENDS** / **IMPLEMENTS** (0.9), **IMPORTS** (0.7), **USES** (0.5), **ACCESSES** (0.4), and **MEMBER_OF** / **INCLUDES** (0.2). `EdgeType` also includes containment, cross-repo, project, contract, and memory-bank edges. Dead-code review uses edge confidence as a review ranking, not as permission to delete.

### Key resolver behaviors

- Monorepo workspace packages and tsconfig path aliases are resolved automatically
- Wiki/HTML content from brain vaults is auto-converted to markdown during ingestion

### Dependency flow

```
schema              (zero internal deps)
  <- parser
  <- resolver
  <- store
algorithms          (zero internal deps — WASM target)
  <- wasm
storage             (zero internal deps)
       <- engine <- (parser, resolver, store, storage, algorithms)
            <- mcp   <- (federation, under the `daemon` feature)
            <- web
federation          (leaf: schema + proto only)
  <- client
  <- mcp (daemon feature) <- daemon
```

### Current resolver upgrade

Resolver generation 34 and parsed-cache version 27 cover changes to the PHP,
C#, and Swift grammars. Force-index older generations to replace captured facts.
Comrak 1.5 changes note heading text and inline-code masking, so eligible vaults
re-derive at Markdown version 8.

Resolver generation 33 used parsed cache 26 and marked same-package calls with
equally ranked candidate files as low-confidence guesses. Force-index earlier
generations to replace the stored call confidence and evidence.

Resolver generation 32 and parsed-cache version 26 recover declarations and
references around a bounded SQLite trigger. The trigger still reports partial
coverage. Force-index repositories carrying earlier generations to publish
the recovered facts.

Resolver generation 31 and parsed-cache version 25 include C# 0.25 and Scala
0.26.15 grammar changes to contextual identifiers, generic calls and declaration
patterns. Force-index repositories carrying earlier generations to replace
persisted parser facts.

Resolver generation 30 and parsed-cache version 24 (nw-1054) record
declaration-position C constant reads and exact C++ qualified const and enum
references. Force-index repositories carrying earlier generations before
trusting dead-code or resolver-sensitive rankings.

Resolver generation 29 and parsed-cache version 23 (nw-809) resolve JS/TS
names destructured from a whole-module binding (`const { f: g } = mod` where
`mod` comes from `import * as mod` or `const mod = require(...)`), and root
exports of `main`/`app` entry files whose stem matches in any case
(`App.tsx`, `Main.ts`), in any directory. `mod as X`, `mod!` and a renamed
property with a default (`{ f: g = d }`) are not handled. Force-index JS/TS
repositories once to publish the new CALLS edges and entry roots.

Resolver generation 25 and parsed-cache version 19 add TypeScript constructor
parameter properties as class fields (members of `abstract class` declarations
now have their class as parent), Rust format-string capture reads, symbol end
lines trimmed to the last non-blank row, Scala method-local `val`/`var` dropped
at parse time (unlike other languages), object-like C/C++ `#define` as
Constants (function-like stays Function), Go parenthesized-composite and
typed-slice element receivers, and same-directory CALLS edges that bind only
within a language family (JS/TS/Vue/Svelte/Astro, C/C++/Objective-C/Swift,
JVM) and never to a one-line function's later top-level calls. Generation 24
and cache 18 incorporate Pascal, Elixir, SystemVerilog, SQL and Objective-C query-capture repairs, plus Rust
module-path resolution for `mod.rs` and crate-root `lib.rs`/`main.rs` files.
Generation 23 and cache 17 include Scala grammar 0.26.9 repairs to Scala 2
given/enum identifiers, typed lambdas, inheritance and expression boundaries.
Generation 22 and cache 16 add anonymous JS/TS default callable owners and
complete Svelte/Vue/Astro destructured-parameter spans.
Generation 21 and cache 15's PHP static-call owner, inheritance and dispatch
facts remain included. Generation 20 and cache 14 cover Dart 0.3 and
PowerShell 0.26.6 grammar changes. Generation 19 and cache 13 add repo-wide PHP function
namespace identities, `use function` aliases and duplicate refusal. Generation 18
and cache 12's Scala grammar 0.26.3 repairs remain included. Existing graphs may
lack those symbols and edges: run
`nestweaver index --repo <path> --force` once per repository after upgrading.
Rejecting an old parse cache does not repair an unchanged, already stored graph.
Generation 17's Go initializer/case lifetimes and earlier receiver/package fixes
remain included; the resolution-dependency sidecar format is unchanged.
PHP declaration edits/additions/removals conservatively revisit repository PHP
callers, reusing valid parses; unresolved names and ambiguity are negative
dependencies absent from the file-edge/import-specifier cache.
Markdown derivation version 5 re-derives eligible vault notes for
heading-path wikilink anchors, collision-free duplicate heading slugs, no tags
from wikilink text, and block ids inside code no longer counting as block
references (code, math and HTML comments are masked); version 4 covered CRLF
frontmatter and link/tag extraction that ignores code, HTML comments, and
dollar-delimited math. If a vault still reports that it needs refreshing, run
`nestweaver brain refresh <vault>` with its configuration and database.

## Conventions

- Rust edition 2024, resolver 2
- `thiserror` for public errors in library crates; `anyhow` only in binary/engine
- `tracing` for structured logging; no `println!` in library crates
- No `unwrap()` or `expect()` in library code outside of tests
- Parameterized queries for all LadybugDB operations (no string interpolation)
- Conventional commits enforced by pre-commit hook (see `.commitlintrc.yml` for scopes)

## CI

- `ci.yml` — path-selected formatting, Clippy, tests, daemon/browser acceptance, security audit and the Required CI gate on PRs and main; coverage and mutation diagnostics are separate opt-in workflows
- `release-please.yml` — automated releases, binary builds for x86_64/aarch64 x linux/darwin

The **Cold Metal daemon smoke** job (`metal-smoke`, macOS-only, in `Required
CI`) now runs `tests/ready_regression_test.rs` as well as `--workspace --lib`
and `tests/daemon_test.rs` (nw-461). That file sat outside BOTH of the other
two gates, which is why all three of this repo's macOS-divergent regressions
— GNU-vs-BSD `tar | grep -q` under `pipefail`, GNU-only `find -printf`, and an
uncanonicalised `/var` vs `/private/var` comparison — reached a human on a Mac
before they reached CI. The project is developed on macOS and released from
Linux runners, so platform divergence is real in both directions.

## Exit codes

Canonical list: the `EXIT_*` constants at the top of `src/main.rs`.

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Error — including the check itself failing |
| 2 | Not found (symbol, service) · `stale-check`: at least one repo needs a re-index — behind HEAD, incomplete, missing, or built by an older resolver generation · `pr-impact --strict`: blocked on a contract-verified breaking change |
| 3 | Ambiguous match (multiple symbols with same name) |
| 4 | Unauthorized (pull) |
| 5 | Unavailable (pull) |
| 64 | Usage error — unknown flag, bad value, missing argument, or a value a tool's schema rejects (`EX_USAGE` from BSD `sysexits.h`) |
| 69 | `daemon status` only: the daemon is unhealthy — running but unreachable, or an owner/endpoint that cannot be verified (`EX_UNAVAILABLE`) |
| 75 | `count-patterns` only: the `--max-millis` budget cut at least one count, so the printed counts (`"truncated": true` under `--json`) are lower bounds; a warning goes to stderr (`EX_TEMPFAIL`) |

**64, not clap's 2.** Clap's default collided with `EXIT_NEEDS_REINDEX`, so a CI
gate could not tell `nestweaver stale-chekc` (a typo) from "your graph is
stale". Anything that gates on exit codes must treat 64 as a usage bug, never as
drift. Note that 2 is overloaded across commands — `case $rc in 2)` is not
portable between `stale-check` and `pr-impact --strict`.

Measured on this branch: `export --format json` → 64 · `export --scope bogus` →
64 · `impact --limit 5000` → 64 · `impact <unknown>` → 2 · `export --format
cypher --scope vault` (valid enums, unsupported *combination*) → 1.
