# Retrieval and mutation diagnostics

Repository-scoped MCP and typed gRPC callers cannot request whole-graph
aggregates (`brain_context`, `code_context`, `project_context`, `dead_code`,
`hub_nodes`, `bridge_nodes`, or `regex_search`). Both detailed and concise
formats refuse before computation. Filtering result rows cannot undo the
influence of hidden repositories on ranks, traversal, counts, or truncation.
Unrestricted callers retain these tools.

The vault tools are refused the same way (`note_get`, `backlinks`,
`brain_broken_links`, `brain_orphan_documents`, `brain_topic_clusters`,
`brain_tag_graph`, `brain_doc_stats` and the `brain_memory_*` tools): `[authz]`
rules grant repositories, not vaults, so a restricted caller reads no vault
content. `brain_search` still answers a restricted caller with code symbols only,
with no note or tag rows, alias expansion or note totals.

`clusters` is the exception for a restricted caller: it runs when `repos` names
only repositories in the caller's view, and is refused with the same typed
permission refusal, before the response cache, when `repos` is absent.
Communities, sizes, ids and `cross_repo_edges_excluded` come from the visible
repositories alone, so an edge to a hidden repository is not counted, and a
hidden repository is reported exactly like one that is not indexed. These calls
never read or write the shared `<db>.clusters.json`. `graph_generation`,
`page_token` and the watcher notice stay store-wide. Scoped calls load only
the selected repositories' symbols and internal edges; cut-edge counts omit
hidden repositories.

Hybrid fusion orders by descending floating-point score, then canonical UID
ascending. Candidate normalization also uses UID order. Unequal scores are
never rounded into ties. Federated brain search applies its per-kind cap after
ranking and deduplication; all `Symbol/*` subtypes share one cap, and kinds that differ only in case (`Note`/`note`, `Tag`/`tag`) share one too, with each row's returned kind unchanged. An explicit
limit wins; otherwise the stricter positive limit resolved by the two tiers is
used (20 for older peers that do not report a limit). `returned_matches`
describes the displayed rows; `total_matches` and its relation retain their
pre-cap meaning. Lexical fallback warnings retain their tier provenance.

A requested semantic leg that cannot contribute leaves graph results available
and reports `semantic_applied: false`, `degraded_components`, and
`semantic_unavailable` with a reason, stage, and remediation. Cancellation
remains an error. Pipeline mismatches include differing field names and safe
values: free-form identifiers are SHA-256 digests, while closed enums, numbers,
and booleans are shown directly. A deliberate full embedding rebuild remains
the way to change an incompatible pipeline.

Index and vault publication reconcile vector liveness against the committed
graph before retiring the durable `.index-dirty` marker. A persistent failure
reports a committed/degraded mutation and keeps the recovery fence. Recovery
reconciles the vectors before ranked queries can trust the publication again.
Repository removal also invalidates that repository's live activity scores;
sidecar read/write failures are reported as reconciliation failures.

Backup staging requires readable global and per-repository statistics. A failed
read cannot publish an archive with invented zero counts. Similarly, failed
upstream or source inventory RPCs cannot become an empty inventory or a
successful connection/removal. `brain list` uses the same inventory on direct
and daemon routes, with `null` JSON counts, human `unavailable`, and a nonzero
exit when a vault's note count cannot be read.

First-index fallback carries the completed full build's `edges_found` count,
just as explicit `--force` does: resolved relationships, inferred cross-repo
calls, and emitted `MEMBER_OF` edges. This is a build count, not all structural
relationships in the database. A true incremental run reports `null` because
it does not measure that population.

Backup packaging validates git-activity payloads before assigning a schema.
Repository-keyed v2 scores are preserved. Recognized legacy flat scores have
no reliable repository ownership, so the staged copy is excluded and the
archive manifest records a warning. Save (including daemon RPC), inspect, and
restore display that warning. The live source file is unchanged. After restore,
reindex each repository with `--with-git-activity` to rebuild these scores.
Malformed, unreadable, and unknown-version payloads fail backup creation.

Trigram refresh reports per-scope live `(UID, trigram)` additions and deletions.
An unchanged full rebuild reports zero deltas, and deleted segment documents
do not inflate counts. Standalone file-symbol deletion commits its regex
invalidation with the deletion, so a delete-only index queues cleanup even
when it has no replacement symbols to insert. Measuring a changed scope streams its prior postings
once; it does not retain a second corpus-sized posting set. If the prior shard
cannot be read, refresh still repairs it, but excludes that scope from posting
totals and names it in `posting_deltas_unavailable` (JSON and gRPC).
A scope that a concurrent writer (for example the vault watcher) advances
while the refresh is publishing it is deferred, not failed: it stays queued for
the background trigram reconciler and is named in `scopes_deferred` (JSON and
gRPC), so `index --with-trigrams` no longer exits 1 after committing because an
unrelated scope moved. Any other refresh failure still fails the command.

`ui --port 0` selects the default port, currently 3000. Successful daemon
responses must contain a nonzero, in-range port; the CLI uses that returned
endpoint for its URL and supervision. A healthy daemon with a persistently
unavailable UI gets at most three repair requests before the CLI exits with an
actionable error. Daemon-outage recovery continues to serve the degraded page.

`admin install-hook` checks the exact NestWeaver command under the `Task`
matcher in `PreToolUse`. Competing hooks, including match-all groups with no
matcher, are preserved. Unsupported settings containers fail without writes;
a successful write is reread and verified before reporting installation.
`admin instructions --for-subagent` prints markdown on a TTY. When stdin is a
PreToolUse JSON event for Task or Agent (Claude Code or Cursor), it prints
dual-format hook JSON with context and a guidance-prefixed prompt, preserving
the other tool input fields. Both response formats retain `allow`; Claude's
explicit deny/ask rules still apply. Other recognizable hook payloads, including
Task/Agent events without a phase, receive `{}` with no decision or mutation.
Empty, non-JSON, or unrelated JSON stdin retains the Markdown output.

Claude's current PreToolUse contract does not inject plain-text stdout as
context. Cursor can import the Claude settings when third-party hooks are
enabled, and accepts either the flat or nested JSON response format. See the
[Claude hook reference](https://code.claude.com/docs/en/hooks#pretooluse-decision-control)
and [Cursor compatibility reference](https://cursor.com/docs/reference/third-party-hooks).
`admin install-hook` installs only Claude settings; it does not register Codex hooks or
implement a shared SubagentStart adapter across hosts.

### Scoped review and exclusion contracts

`detect_changes` keeps the display limit separate from its computation budget.
It now limits reverse/forward traversal to 2,000,000 node/edge inspections and
uses a shared 60-second deadline for database reads and traversal. A stopped
analysis returns `status: partial`, `gate_state: degraded-unknown`, notifications,
`work_budget_exceeded` and/or `deadline_exceeded`. Counts marked `gte` are lower
bounds, including an empty result after a database deadline; they do not mean
no impact. Raising `limit` does not raise these budgets. Split the request or run
the full test suite. This is bounded partial analysis, not a continuation token.
Database timeouts are cooperative in LadybugDB; they cannot preempt an OS-level
storage stall. The client RPC deadline remains the final transport safeguard.

`phase_millis` separates planning, graph loading, traversal, and sorting. For
reference, the first 56 Rust files from `git diff --name-only v7.0.0 5149d22c --
'*.rs'` completed on the pre-change local graph in 46.076 seconds at `limit=1000`,
returning 361,171 bytes. A second run completed in 41.820 seconds while a concurrent
`brain status` read completed in 3.134 seconds; impact was still running before
and after the status read. This is an equivalent historical-delta fixture, not a
claim to have recovered the original timed-out request or a portable benchmark.
The regression suite also exercises a deterministic smaller work budget over a
56-file graph and verifies that partial analysis cannot yield a clean gate.

Code index results and each `brain_status.repos` entry disclose
`exclusion_inventory` separately from skipped/failed source files. Its
`tracked_files` is the exact number of Git-index paths matched by configured
repository excludes; null means Git inventory was unavailable. It does not
estimate untracked descendants of pruned directories. `patterns` states the
configured boundary; index reports also include `observed_paths` encountered by
the walk. Status does not walk pruned subtrees to populate that list. Explicit
excludes do not trigger parse-failure or size-policy warnings. Default skip
directories and genuine parse failures retain their existing coverage warnings.
Full, incremental, unchanged, forced and watcher updates apply the same
compiled repository policy, including deletion of obsolete watcher rows.

Local policy lookup recognizes existing filesystem aliases, including macOS
`/var` and `/private/var`, for both `exclude` and `unskip`. Remote references and
unavailable paths retain lexical matching.

A live daemon reloads `exclude` and `unskip` from its canonical bound config
when admitting an index or registering a code watcher. A running watcher keeps
its registration-time policy snapshot; restart that watcher to adopt edits.
Status exclusion inventory reflects the current configured boundary, even before
another index applies it to the graph. Invalid config edits fail these operations
instead of silently reusing stale policy. Identity, authorization, indexing
limits and other daemon settings retain their startup semantics.

Impact JSON preserves both `local_impact` and `org_wide_impact` when federated.
Within an impact result, `nodes` and `impact_nodes` are additive aliases of the
same list; `symbol` is the caller's query, `target` is a resolved UID or null,
and `note` is always present. Runtime status has
`runtime_telemetry: unavailable` when a transport has no daemon-runtime values;
null runtime fields do not establish health. Deliberately disabling semantic
retrieval is distinct from a missing semantic capability.

After `setup` writes or reconciles a registration, it reads back the stored
invocation. A bounded MCP `initialize` / `tools/list` probe runs only when the
command resolves to the running NestWeaver executable, its arguments use the
allowlisted MCP form and its database is an existing nonempty file. Repository
wrappers, other binaries, custom environment overrides and unsupported arguments
are preserved but not executed; their activation must be verified in the host. It never invokes a tool or claims that the host session has
activated the server. Missing databases skip the probe to avoid creating a
new database. A failed probe is reported independently of the configuration
write; restart the host and inspect its available tools. The ten-second total
probe budget includes both requests, and individual responses cannot exceed
256 KiB. Cursor's generated guide lists only the registered lite capabilities.

The generic setup probe skips disabled registrations and host-specific working
folder, environment-file, environment-inheritance, remote-URL or interpolation
settings rather than approximating a different command context. See the
[Codex MCP configuration reference](https://learn.chatgpt.com/docs/extend/mcp?surface=cli)
and [Cursor MCP configuration reference](https://cursor.com/docs/mcp). These
registrations must be verified in their host; the configuration remains intact.
An installed 10.0.0 stdio server was also exercised directly with the generated
lite arguments: it negotiated `2024-11-05`, advertised tool capability, and
returned the six registry tools in 0.019 seconds. This confirms server protocol
compatibility, not a running Cursor/Codex/Claude host session.

`affected_tests` with `base_ref` accepts ordinary repositories, registered
linked worktrees (including worktrees of a bare clone) and submodules, and
self-contained separate metadata inside the checkout. External separate metadata requires a matching explicit
`core.worktree` registration: `git --git-dir <directory> config core.worktree
<absolute-work-tree>`. Mismatching registrations, a gitfile naming a bare
repository, arbitrary external gitfile targets, alternates (including reference
clones), metadata symlinks, repository config includes, partial/promisor clones,
and alternate ref-storage backends such as reftable are refused. Symlinked
`hooks`, `lfs`, `rr-cache` and `description` entries and the fsmonitor daemon
socket are tolerated, since the inspection never reads them. A gitfile,
`commondir` or worktree `gitdir` value with surrounding whitespace or an
embedded line break is refused, and the common directory Git resolves must
equal the validated one. A refusal names the selected repository and the kind
of problem, never a metadata path.
These checks also apply to ordinary `.git` directories and linked worktrees'
common metadata. They walk object and ref directories,
so repositories with many loose objects incur additional inspection time.
Metadata alone cannot establish the provenance of arbitrary copied repositories.
Config preflight disables repository discovery so Git cannot read includes
before validation. Config files over 1 MiB are refused; preflight subprocesses
also have time and output limits.

The diff compares committed and staged names, then inspects tracked worktree
changes. Git can hash worktree contents when checking a racy index, so every
clean/process filter configured in the repository or its common directory is
neutralized before inspection; textconv and fsmonitor programs are disabled
too. System and global Git configuration and attributes are ignored, except
that the operator's own `safe.directory` entries are forwarded so trusted
repositories owned by another user still work. Converted files and touched files whose
bytes are unchanged may be conservatively selected. A normal Git index refresh
can clear stat dirtiness. Every submodule path is conservatively selected to avoid running
submodule programs while inspecting its dirtiness. Inherited Git routing and
configuration variables are ignored. Refused metadata paths and raw Git stderr
are omitted from errors; the selected repository is still identified.

`base_ref` requests re-read live Git state on every call, including identical
requests; explicit `changed_files` inputs retain graph response caching.
Pass either `changed_files` (alias `files`) or `base_ref`, not both: the pair is
refused as invalid arguments instead of silently ignoring `base_ref`. The
`repo` argument (name or UID) names the repository `base_ref` diffs; with
several repositories visible and no `repo`, the call is refused. The CLI twin
behaves the same way: `affected-tests --files` requires `--repo` when more than
one repository is indexed (exit 64), and its paths resolve in that repository
only.

Source indexing preserves the walk's ignore policy when restoring committed
files missing from the graph. A tracked source matched by Git ignore rules
stays excluded across plain and forced indexes; a newly ignored incumbent is
removed. One unreadable-directory disclosure covers its descendants. Only the
final restoration plan logs individual read failures, up to ten per run plus
a summary. An unchanged-commit index still enumerates committed paths to verify
coverage, but only missing eligible sources are prepared. When a known commit's
tree cannot be listed (for example, a damaged object store), a full index (the
daemon's `nestweaver index` route) still indexes the working tree and reports a
`ReadError` skip for `.` so coverage does not read complete; an unknown commit
fails. The incremental route (server mode) discloses an unavailable tree or
source walk the same way at an unchanged commit, and fails at a changed one.

An unreadable source in a language that cannot carry API contracts is skipped
and disclosed as a `read_error` row, so coverage reads degraded and the index
still completes. An unreadable JavaScript, TypeScript, Java or Kotlin source
still fails the index closed: it may hold route handlers, and skipping it would
publish a contract set without them. (An unreadable Rust source is skipped on
the index path even when the repository has gRPC `.proto` specs; strict
contract derivation still fails on it.) A source that vanishes during the scan,
as during a checkout or rebase, is treated as a deletion, including during
strict contract derivation. One malformed OpenAPI spec that never published
contracts is skipped and disclosed as degraded coverage instead of failing
every index.

Edits to `.gitignore`, `.ignore` and `.git/info/exclude` are reconciled by the
code watcher: newly hidden sources are retracted and newly visible ones are
admitted, and startup reconciliation drops graphed files the walk now hides.
(`.git/info/exclude` edits apply only when the watcher sees events inside
`.git`; a linked worktree's shared exclude file is not covered.) A code watcher
that cannot publish a batch is reported by `brain status` instead of staying
silent.

A code watcher batch resolves the files it changed the same way a full index
does: it builds the resolver's view of the whole repository from the parse
cache, so re-exports (for example through a Python `__init__.py`) and
type-aware member calls into unchanged files keep their edges, and it records
the same dependency rows. A file the batch cannot re-parse keeps its existing
edges. The daemon keeps one parse cache per database in memory and refreshes it
each batch instead of reloading it from disk on every save.

An incremental index that is killed part-way leaves a per-repo "publication
incomplete" record: `stale-check` reports that repository as `incomplete` and
the next index rebuilds it in full, so a partial graph never reads as current.

Source or contract preparation failures before graph writes retire a fresh
publication marker and generation reservation, so correcting the input permits
a plain retry. A recovered marker remains fenced because a previous writer may
have committed changes. Ranking commands distinguish unreadable or malformed
resolver metadata from a missing generation record: text warns that verification
failed, and JSON carries `resolver_generation_error` with `rankings_stale: true`.
Cached ranking results cannot hide that verification failure.

## HTTP health, version and counts

`GET /api/v1/health` and its `/health` alias return lightweight JSON health
with `status` and `product_version`. `GET /api/v1/version` exposes that same
product version separately from `graph_generation` and `pagerank_generation`.
The generation numbers describe indexed graph state, not the installed product.

`GET /api/v1/brain/status` is an indexed-vault counts snapshot. It does not
promise the daemon runtime fields exposed by CLI `brain status`.

A truncated overview preserves its limit and omitted count. It does not
advertise an available continuation unless a usable cursor is supplied.

## CLI compatibility notes for the next release

An invocation combining `export --scope vault` with a code-only format
(`msgpack`, `cypher` or `mermaid`) now exits 64 with the existing
`export_scope_unsupported` diagnostic. It previously exited 1. This combination
is invalid from its arguments alone, so validation precedes database access and
uses the usage-error code. Valid requests that fail because of data or runtime
state retain their existing failure codes.

`extensions set <uid> <key> <value>` accepts a JSON value and routes it through
the same daemon mutation gate as MCP `set_extension`. For a string value, pass
JSON quotes, for example `nestweaver extensions set sym:example owner '"team-a"'`.
There is no direct sidecar-write fallback when the daemon is unavailable.

MCP `unset_extension` reports the commit outcome in `removed` and `status`
(`removed` or `absent`) on every route, and its response is bounded: a `uid`
over 1024 bytes is not echoed; the response carries `uid_bytes`, `uid_digest`
and `uid_echo_omitted: true` instead, so a committed removal is never reported
as an output-budget refusal. `query_extensions` (key and value mode) lists each
legacy entry whose uid is over 1024 bytes under `oversized_entries` (at most 20,
each with `uid_digest`, `uid_bytes`, a 64-character `uid_prefix` and up to 8
`keys`). Remove one with `unset_extension {uid_digest, key}`: exactly one of
`uid` and `uid_digest` is required, the digest is the lowercase 64-hex BLAKE3 of
the uid, and it only ever addresses an over-limit uid. A digest that matches
nothing (stale, forged, or the digest of an ordinary uid) removes nothing and
reports `absent`; a digest matching more than one entry is refused and removes
nothing.

The CLI has the same handle. `extensions list` prints a legacy uid over 1024
bytes as `uid_digest=<hex> bytes=<n> prefix=<first 64 characters>` instead of
in full, and `nestweaver extensions unset --uid-digest <hex> <key>` removes one
property from it (the single positional is then the key). Passing both a uid and
`--uid-digest`, neither, or a digest that is not 64 lowercase hex characters
exits 64.

`set_extension` (MCP and `extensions set`) refuses a blank key and a key with an
invisible, separator or bidi character (Unicode format characters, Hangul
fillers, the Braille blank, Khmer inherent vowels and U+2028/U+2029; ZWJ and
ZWNJ are allowed), the same rule it applies to uids. A key may not start with a
combining mark. `unset_extension` and `query_extensions` can still name
an existing key of that kind, so it can be removed.

Crash recurrence diagnostics qualify the exact NestWeaver CLI process name,
reported package version, a valid report date within the last 30 UTC calendar
days, and engine frames on the faulting thread. Operator/test termination
signals are excluded. The report includes its date, signal and thread identity.
This is a version-scoped check: reported build metadata is recorded, but an
executable hash or Mach-O build UUID is not verified. A matching version alone
does not identify one exact compiled artifact. Missing or malformed report
metadata remains disclosed as incomplete evidence.
