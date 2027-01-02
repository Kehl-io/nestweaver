# Instance Config Guide

An instance config tells NestWeaver which repos to index, how they relate
to each other, and what cross-cutting features span them.

## Quick Start

Start with the canonical minimal fixture, then validate it before using it:

```sh
cp examples/minimal-instance.toml nestweaver-instance.toml
nestweaver config validate nestweaver-instance.toml
```

`config validate` parses the file and also checks what parsing alone does not: the `[embedding]` retrieval weights must be finite and non-negative, with a positive finite sum, and no two `[[repos]]` entries may share a `name` (case-insensitive) or a `url`. A violation exits 1 (`--json`: `"valid": false`). Two `url`s count as the same when they name the same local directory. Absolute paths that exist are compared after symlinks, `.` and `..` are resolved. Other local paths are compared after `.` segments and trailing slashes are dropped. Remote URLs (`https://…`, `git@host:path`, `file://…`) and paths that start with `~` are compared as written. A relative path is never compared with an absolute one.

The daemon applies the same rules when it starts, when `daemon restart` or the automatic restart after an upgrade prepares a replacement, and when the admin API reloads the config. A negative or non-finite weight, an all-zero or overflowing weight sum, or a duplicate `url` stops it. The daemon refuses to start. A restart is refused before the running daemon is stopped. A reload leaves the running config in place. Positive finite weight sums are normalized to proportions at query time, including after a successful reload. A duplicate `name` prints a warning at daemon start; `config validate` still rejects it. While a daemon runs, an edit that adds a duplicate `url` makes `index` and `watch` refuse until the file is fixed. The daemon remembers its verdict on the config until the file's content changes, so what a `url` resolves to (a symlink retargeted, a directory created later, a mount that appears) is re-checked only at the next config edit, reload or restart.

A config file larger than 4 MiB, or one that is not a regular file (a FIFO, socket, device or directory), is refused on every route, including process substitution (`--config <(…)`) and `/dev/stdin`: write the config to a file. Use a regular database file or a new database path for `--db`; special files are not supported.

It contains every required setting and no repository declarations:

```toml
instance_id = "minimal-example"

[snapshot_storage]
backend = "local"
path = "~/.local/share/nestweaver/minimal/snapshots"

[workspace]
backend = "local"
path = "~/.local/share/nestweaver/minimal/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"
```

Add one or more `[[repos]]` entries when the instance should declare remote
repositories, then:

```sh
# Index each repo
nestweaver index --repo ./frontend --db ./my-project.lbug
nestweaver index --repo ./backend --db ./my-project.lbug

# Query across both
nestweaver search "UserService" --db ./my-project.lbug
nestweaver context UserService --db ./my-project.lbug
```

## Config Reference

### Required settings

#### `instance_id`

A unique name for this instance. Used in UIDs and registry.

```toml
instance_id = "my-project"
```

#### `db` (optional)

Selects the graph database for commands invoked with `--config`, so callers do
not also need `--db`.

```toml
db = "/path/to/brain.lbug"
```

An explicit `--db` takes precedence. When `db` is absent, NestWeaver uses
`NESTWEAVER_DB` and then `./nestweaver.lbug`.

#### `expected_brain_uuid` (optional)

Binds the config to one logical brain, independently of its path or
`instance_id`. When set, NestWeaver refuses to query, index, or start a daemon
against a database with a different graph-owned identity.

```toml
expected_brain_uuid = "2ad44321-c93b-49b1-953c-626a00586673"
```

This is an assertion, not an adoption mechanism. If the configured database is
missing, NestWeaver will not create a new brain under the expected UUID. Restore
or rebuild the expected brain explicitly. UUID spellings are canonicalized
during config validation, and malformed or nil UUIDs are rejected.

Inspect and intentionally bind identity with:

```sh
nestweaver instance identity --db /path/to/brain.lbug
nestweaver instance adopt-identity ./instance.toml --db /path/to/brain.lbug --dry-run
nestweaver instance adopt-identity ./instance.toml --db /path/to/brain.lbug
```

`adopt-identity` changes the config assertion; it never rewrites graph identity.
NestWeaver validates the complete edited TOML and durably replaces the config
while preserving its comments and formatting.

#### `[snapshot_storage]`

Where snapshots are stored for distribution.

```toml
[snapshot_storage]
backend = "local"          # "local" | "s3" | "gitlab"
path = "/path/to/snapshots"
```

#### `[workspace]`

Where source code is pulled on demand. In server mode the same `path` is the
root of the bare clones the worker keeps (`<path>/<name>_<hash>.git`); when it
is empty the root falls back to `workspace/` beside the database. The daemon
logs the effective clone root at startup (`bare clone root`). `~` and `~/...`
expand to the home directory; an absolute path is used as is; any other
relative path is relative to the database directory. The value is read at
startup: a change takes effect at the next restart and does not move existing
clones (the worker re-clones into the new root).

For a full backup, pass `--config <instance.toml>` to `backup save --include-clones`
even when you specify `--db`. A stopped daemon leaves the CLI to select the
clone root from that config. Restart a running daemon after changing the clone
root or it will refuse a full backup. Without a config, the offline CLI uses `workspace/`
beside the database. A missing or unreadable custom workspace fails the backup
and leaves an existing archive intact. Restore places clones under `workspace/`
beside the database, so either point `path` there or let the worker re-clone.

```toml
[workspace]
backend = "local"
path = "/path/to/workspace"
```

#### `[inference]` (required)

Required connection settings for the remote inference subsystem, including the
models used for remote embeddings and summaries. It has no global default, so
each instance explicitly selects its endpoint and models. It is separate from
the semantic-search subsystem in `[embedding]`.

```toml
[inference]
endpoint = "http://localhost:11434"   # Ollama, vLLM, or any OpenAI-compatible API
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"
```

#### `[embedding]` (optional; defaults apply)

`[embedding]` independently configures local or external semantic search and
hybrid retrieval weights. Its defaults apply when the section is omitted; it
does not inherit settings from `[inference]`. The semantic layer finds related
symbols, notes, and headings as seeds for graph retrieval.

`model_id` here is the default for a *fresh* database. When you run `nestweaver
embed`, NestWeaver records the model actually used, and the daemon loads that
recorded model at startup regardless of this setting — so a database always uses
a model matching its stored vectors. The default `all-MiniLM-L6-v2` is 384-dim,
fast, and CPU-friendly (best for most users); `thenlper/gte-base` is 768-dim for
higher-quality retrieval. Any mean-pooled BERT-compatible HuggingFace model
works.

```toml
[embedding]
model_id = "sentence-transformers/all-MiniLM-L6-v2"  # default for fresh DBs; the embedded model is recorded & auto-loaded
# cache_dir defaults to the platform-native cache directory:
# ~/Library/Caches/nestweaver/models on macOS, $XDG_CACHE_HOME/nestweaver/models
# (or ~/.cache/nestweaver/models) on Linux. Explicit values may use ~/.
# If unavailable or non-UTF-8, a UTF-8 HOME uses ~/.cache first. The final
# fallback is /var/cache/nestweaver/models on Unix or C:\ProgramData\nestweaver\models
# on Windows; set cache_dir explicitly if that system location is not writable.
# cache_dir = "~/Library/Caches/nestweaver/models"
accelerator = "auto" # auto | metal | cpu
auto_repair_cache = true # default; set false to require an explicit `nestweaver embed` for every recovery

# Optional: use an authoritative external API instead of the local model.
# external_endpoint = "https://api.openai.com"
# external_model = "text-embedding-3-small"

# Retrieval fusion weights (finite and non-negative, with a finite positive sum).
# The runtime normalizes them to proportions; config validation rejects invalid triples.
weight_ppr = 0.40         # graph structure (Personalized PageRank)
weight_bm25 = 0.25        # text match
weight_semantic = 0.35    # embedding similarity

# Seed selection
always_blend_semantic = true   # add semantic matches to PPR seeds even when name resolution succeeds
semantic_seed_limit = 5        # top-k semantic hits used as PPR seeds
semantic_search_limit = 200    # top-k semantic hits fed into fusion
```

| Field | Default | Description |
|-------|---------|-------------|
| `model_id` | `"sentence-transformers/all-MiniLM-L6-v2"` | Default local model for fresh DBs (any mean-pooled BERT-compatible HF model). The model a DB was embedded with is recorded and auto-loaded, overriding this. |
| `cache_dir` | platform-native | Hugging Face cache root. Default: `~/Library/Caches/nestweaver/models` on macOS, `$XDG_CACHE_HOME/nestweaver/models` (or `~/.cache/nestweaver/models`) on Linux. If unavailable or non-UTF-8, a UTF-8 home supplies `~/.cache/nestweaver/models`; only then does it fall back to `/var/cache/nestweaver/models` on Unix or `C:\ProgramData\nestweaver\models` on Windows. Set `cache_dir` explicitly if the final system location is not writable. An explicit leading `~/` is expanded against the user's home directory. hf-hub may leave a resumable `.incomplete` file in the model cache if the seed thread is abandoned at process exit; that is a resume point, not corruption. |
| `accelerator` | `"auto"` | Local device policy; exact behavior is below. Ignored for an external backend. |
| `auto_repair_cache` | `true` | Let the daemon re-download a missing local model cache in the background. Opt-OUT: an absent `[embedding]` section still auto-repairs, and only an explicit `false` disables it — which makes every recovery require an explicit `nestweaver embed`. Conditions and bounds are below. |
| `external_endpoint` | — | Optional authoritative external embedding API endpoint |
| `external_model` | — | Model name for the external endpoint |
| `weight_ppr` | `0.40` | Fusion weight for graph structure (Personalized PageRank) |
| `weight_bm25` | `0.25` | Fusion weight for BM25 text match |
| `weight_semantic` | `0.35` | Fusion weight for embedding similarity |
| `always_blend_semantic` | `true` | Add semantic matches to PPR seeds even when name resolution finds results |
| `semantic_seed_limit` | `5` | Top-k semantic hits injected as PPR seeds |
| `semantic_search_limit` | `200` | Top-k semantic hits fed into fusion scoring |

Device policies for the local backend are exact:

| Value | Behavior |
|-------|----------|
| `auto` | Metal in a Metal-enabled build; CPU only when Metal is not compiled. A Metal failure is reported; `auto` does not retry on CPU. |
| `metal` | Requires Metal to be compiled and both device creation and the full model inference probe to succeed. Failure leaves embedding state `failed`; CPU is never selected. |
| `cpu` | Selects CPU directly and never probes Metal. Use this for an intentional CPU deployment or to opt out of Metal. |

`auto_repair_cache` is narrow on purpose. Repair starts only when a boot load
fails with a typed missing-artifact cause, the backend is local, **and** the
database's verified persisted embedding identity already names that model. It is
therefore **never a first-time download**: a model you have never embedded with
is not fetched automatically, because nothing records that the database wants it.
The work is bounded at 5 attempts, backing off 30s / 2m / 8m / 30m (each jittered
±20%) and stopping early on a permanent error (404, 401, 403, permission denied,
ENOSPC). It runs detached after the daemon binds its socket, so it never delays
boot, and it exists only in builds with the `embed` feature — elsewhere a failed
boot load stays failed until you run `nestweaver embed`.

An external endpoint is authoritative. NestWeaver does not load or invoke the
local backend after an external load, readiness, or request failure. Fix the
endpoint, or follow the forced re-embedding procedure below to switch to a local
backend.

#### Daemon embedding preflight

For the normal daemon route, `nestweaver embed --db <path>` first reports an
embedding plan: the number of nodes in scope, the number eligible to embed, and
the number already present in the authoritative embedding sidecar. With the
default incremental behavior, sidecar entries are skipped; `--force` makes every
scoped node eligible. If the plan has no eligible nodes, the command succeeds
without loading the embedding model.

The plan is a point-in-time observation. Files indexed after the plan are
handled by a later embed or the daemon's incremental watcher. If the command
reports that the daemon does not support preflight after installing an updated
binary, restart that daemon for the same database:

```sh
nestweaver daemon --db <path> restart
```

Daemon startup is cache-only. It does not contact Hugging Face or download
missing model files during boot. That no longer makes a missing cache an
operator chore, though. When the cache lacks the model the database already
records, `nestweaver embed --db <path>` recovers it in a single call — **no
`daemon stop` and no restart**. It downloads the missing artifacts, loads them,
prints one line ahead of the normal summary, and exits 0:

```sh
nestweaver embed --db /absolute/path/to/brain.lbug
# Downloaded missing embedding model '<id>' into <cache-dir> and loaded it (device: <device>).
```

The daemon may also have fixed it without being asked: with `auto_repair_cache`
left at its default, the same download runs as a bounded background seed once
the socket is bound.

`--local` is the direct, daemon-free route rather than the fix for a missing
cache. Its required form is `nestweaver embed --db <path> --local --model-id
<id> --cache-dir <path>`, and it is what you want when CHOOSING a model rather
than restoring the recorded one.

Do not omit `--local` on that path. The flag is what makes the command direct;
without it `embed` routes to the daemon, which repairs the model this database's
own recorded identity names — not the `--model-id` you just typed. Before
nw-484 that detour simply failed, because the daemon was cache-only and could
not populate anything; now it succeeds at the wrong thing, which is harder to
notice. The direct command also receives `--cache-dir` from the shell, so prefer
an absolute path or `$HOME/...`; the leading-tilde expansion described above
applies to the TOML setting.

##### Watching a repair happen

`nestweaver brain status` is how you observe either recovery. While a seed is
running the embedding state reads `"seeding"` — which takes precedence over every
other state, `ready` included, and reports `degraded_components: ["semantic"]` —
next to a `Download:` progress line naming who asked for the download and which
attempt is in flight:

```text
Download:  <done> of <total> (automatic repair, attempt N of M)
Download:  <done> of <total> (requested by nestweaver embed)
Download:  retry N of M in <duration>
```

##### External embedding batches

An external provider must return one vector per input. It may omit every
`index` and return vectors in request order, or include each zero-based index
exactly once in any order. NestWeaver rejects the entire batch if the count
or indices are invalid. After correcting the provider, rerun the same embed
command to fill missing vectors. If an older version already saved vectors
against the wrong inputs, use `--force` with the same endpoint and model to
regenerate the affected scope.

##### Switching backends on purpose

Switching from an external backend to a local model requires more than removing
`external_endpoint`: the database records the external model that produced its
vectors, and that recorded model overrides the configured local default at
daemon startup. **This is an intentional model switch, and the only case here
that still needs a stop/start** — `--force` appears because you are deliberately
discarding the recorded model and its vectors, never because a download is
missing. Remove `external_endpoint`/`external_model`, stop the daemon, and
replace both vectors and recorded metadata with a forced direct-local embed:

```sh
CONFIG=/absolute/path/to/nestweaver-instance.toml
DB=/absolute/path/to/brain.lbug
MODEL=sentence-transformers/all-MiniLM-L6-v2
CACHE="$HOME/.cache/nestweaver/models"
nestweaver daemon --db "$DB" stop
nestweaver embed --db "$DB" --local --model-id "$MODEL" --cache-dir "$CACHE" --force
nestweaver daemon --db "$DB" start --config "$CONFIG"
```

#### `[ranking]` — Retrieval ranking policy

```toml
[ranking]
track_interactions = false   # default
enable_prf = false           # default
```

| Field | Default | Description |
|-------|---------|-------------|
| `track_interactions` | `false` | Record MCP interaction telemetry to the `<db>.interactions.json` sidecar, which feeds usage-based ranking. Local-only: UIDs and timestamps, no content. The CLI `--track-interactions` / `--no-track-interactions` flags override it per invocation; passing neither inherits this value. |
| `enable_prf` | `false` | Pseudo-relevance-feedback query expansion on BM25 searches. The CLI `--prf` flag and MCP `prf: true` override per call. |
| `dampen` / `boost` | — | Path-glob priors on result relevance. |
| `test_path_patterns` | built-in list | Substrings that deboost test/fixture paths in symbol-name ranking. |
| `git_activity_weight` | `1.2` | Weight of the git-activity recency rescale on `pagerank_score`. Applies only when a `<db>.gitactivity.json` sidecar exists. |

`track_interactions` lives here rather than existing only as a CLI flag because
it is a durable per-brain policy, and `nestweaver setup` regenerates every
`.mcp.json` it manages — so a flag hand-added to a generated config was dropped
on the next setup run, leaving the feature unreachable through the supported
install path. Setting it here reaches every generated registration at once.

Note this is not only telemetry: the recorded scores re-rank results, so
enabling it changes retrieval output. The effect is deliberately capped: the
walk itself is personalized on the seeds alone, and after it converges a node
the seed already reached is scaled by at most `1 + w` by how often agents used
it. A node the seed cannot reach is never added, however often it was used.
Treat it as a ranking change rather than pure logging.

For a generated MCP registration to see any of this, it must be started with
`--config`. `nestweaver setup` emits that automatically.

#### `[git]`

How to authenticate git operations. In server mode the method applies to the
bare clone, fetch and the poll `ls-remote` as well as to pulls, even though
those commands ignore the host's global git config and credential helpers. A
failed private-repo clone names `credential_method` as the remedy. The value
is read at startup; changing it takes effect at the next restart.

- `gh` uses `gh auth git-credential` (the GitHub CLI must be logged in).
- `env` answers with `GH_TOKEN` (or defers to `GIT_ASKPASS`), only for
  `github.com` and the host in `GH_HOST`, never other hosts.
- `ssh` uses SSH keys; use `ssh://` repo URLs.
- `credential-helper` means the ambient git config. Server mode withholds the
  ambient config on purpose, so in server mode this method authenticates
  nothing; choose `gh`, `env` or `ssh`.

```toml
[git]
credential_method = "gh"   # "gh" | "env" | "ssh" | "credential-helper"
```

#### `[[repos]]`

List of repositories to index. `url` is required. `name` is an optional display
alias, and `type` is optional: omit it (or set `type = "code"`) for source code,
or set `type = "vault"` for a markdown vault.

```toml
[[repos]]
url = "https://github.com/myorg/frontend"
name = "frontend"       # optional display alias

[[repos]]
url = "https://github.com/myorg/docs"
type = "vault"          # optional: "code" (default) | "vault"

[[repos]]
url = "https://github.com/myorg/backend"
sparse = false        # optional: disable sparse checkout (default: true)
pin_sha = "abc123"    # optional: pin to a specific commit
```

Other optional `[[repos]]` keys:

| Key | Default | Description |
|-----|---------|-------------|
| `use_git_activity` | on | `false` stops git-activity recency from rescaling this repo's CodeRank (for a vendored or generated repo where commit recency is noise). Only applies when a `<db>.gitactivity.json` sidecar exists (`index --with-git-activity`). |
| `unskip` | `[]` | Directory NAMES (not globs) from the built-in skip list (`public`, `vendor`, `dist`, …) to re-admit for this repo. A name matches that path component at any depth, so `unskip = ["public"]` re-admits every `public/`. The opposite of `exclude`. |
| `branch` | default branch | Server mode: the branch the server fetches. See [Server Mode](../server-mode.md). |
| `poll` | adaptive | Server mode: a fixed polling interval (for example `"2m"`) instead of the adaptive one. See [Server Mode](../server-mode.md). |

> **A path must appear here to be WATCHABLE, not just to be indexed.**
>
> `[[repos]]` is the allow-list the file watchers check. Indexing a path with
> `brain add` registers it in the *database*, which is a different registry —
> `brain status` will list the vault while `brain watch` still refuses it:
>
> ```
> vault path /Users/me/brain is not in the instance config's [[repos]] allow-list
> ```
>
> For a local vault, that means a `file://` entry with `type = "vault"`:
>
> ```toml
> [[repos]]
> type = "vault"
> url = "file:///Users/me/brain"
> ```
>
> Restart the daemon after adding it. The allow-list is deliberate: without
> `--config` the daemon falls back to a system-root denylist, and this list is
> what prevents watching an entire home directory.

##### `exclude` — skip code the repo tracks

`exclude` takes glob patterns, matched against repo-relative paths, for source
the repo commits but the graph should not hold.

```toml
[[repos]]
url = "git@github.com:myorg/wordpress-site.git"
exclude = [
  "web/wp-content/plugins/**",   # vendored third-party plugins
  "web/wp-content/themes/**",    # upstream theme
  "**/*.min.js",                 # generated bundles
]
```

**Reach for this last.** The indexer walks with `ignore::WalkBuilder` and
already honours `.gitignore`, the global gitignore, and `.git/info/exclude`, so
anything git ignores is skipped with no configuration at all. If the goal is to
drop build output, dependencies, or media, put it in one of those files and
every other tool benefits too. `exclude` exists for the case they cannot
express: code that is *deliberately committed* and still not yours to reason
about — a vendored plugin tree, a checked-in SDK, generated bundles.

Notes:

- **Matching.** The `url` is compared against the repo's identity url **or** its
  local checkout path, so `git@github.com:myorg/site.git`,
  `file:///Users/me/dev/site`, and `/Users/me/dev/site` all resolve to the same
  entry. Requiring one spelling would let a declared exclude silently do
  nothing.
- **Pruning.** A pattern ending in `/**` also prunes the directory it names, so
  an excluded tree is never descended rather than walked and filtered. That is
  the difference between skipping 8 GB and reading it.
- **Invalid globs fail the load.** A malformed pattern is an error naming the
  offending glob, not a silently dropped rule — a typo that quietly indexed a
  vendored tree is the failure this is guarding against.
- **Excludes apply to every index route** — full, incremental, and the
  first-index fallback — so every route indexes the same files.
- **Changing `exclude` needs a re-index** of that repo. Previously-indexed files
  are not retroactively removed by editing the config alone.
- **Server mode honours `exclude` and `unskip` too.** Repos the server clones and
  indexes (blobless bare clones) apply them exactly as a local index does. A
  change queues a full re-index on reload and, if needed, on the next server
  start. Dead-lettered repositories stay quarantined until explicitly retried.
  Source files
  that are not valid UTF-8 are indexed with the invalid bytes replaced, as they
  are locally, rather than failing the repo.

### Optional sections

#### `[daemon]` — Daemon lifecycle policy

```toml
[daemon]
# macOS only. Emit RunAtLoad into the generated launch agent so the daemon
# is *started* at login, not merely registered. Off by default.
start_at_login = false  # default
```

Without `RunAtLoad`, launchd registers the agent at login but never starts it.
`nestweaver daemon start` compensates with an explicit `launchctl kickstart`,
which covers install time but **not a reboot** — after restarting, the daemon
comes back only if something else starts it (typically the desktop app running
as a login item). If you use the CLI or MCP without the app, enable this.

It is opt-in rather than on by default because `RunAtLoad` boots a daemon that
loads an embedding model at *every* login, including sessions that never touch
NestWeaver. The one-hour idle exit bounds that cost but does not remove it.

The setting is read from the config the launch agent will run with, so it only
takes effect on a `daemon start` that was passed a `--config` (directly or via
persisted config intent). Do not hand-edit the generated plist: every
`daemon start` overwrites it with generated content.

#### `[pr_impact]` — Pre-push / CI strict-gate policy

Controls what `nestweaver pr-impact --strict` (and the strict `hooks --install
--strict` pre-push hook) blocks a push on. Absent ⇒ the default policy below.

```toml
[pr_impact]
# Block --strict on a contract-verified breaking change — a decidable API
# signature break (BreakTier::Breaking). Precision-first: on by default.
strict_block_on_breaking = true    # default
# Also block --strict on a *complete* High-risk (heuristic) run
# (GateState::RiskFlagged). Off by default — the risk score stays advisory so a
# legitimate change to a central symbol isn't blocked by a high score.
strict_block_on_high_risk = false  # default
```

A degraded/incomplete run is never blocked on risk regardless of these settings
(an incomplete traversal can't be trusted to have found the risk). With both
switches `false`, `--strict` is advisory (exit 0). `pr-impact` discovers this
config at `<repo>/.nestweaver/instance.toml`.

#### `[authz]` — Repository, project metadata, and vault authorization

Optional scoping for MCP tools and daemon RPCs on MCP-HTTP and daemon gRPC.
`[authz.rules]` grants repositories by glob matched against each repo's
`url`/`uid`. `[authz.project_rules]` grants project metadata by exact,
instance-qualified project UID. Use `proj:<instance>:<hash>` with a 12-character
lowercase hexadecimal hash. Config loading rejects malformed UIDs. A
well-formed UID can be granted before the project is created. Project grants do
not imply repository access, and repository grants do not imply project
metadata access. **Absent or empty
policy ⇒ disabled ⇒ every caller sees all repos and projects — zero behavior
change.** Either kind of rule enables fail-closed policy; unknown/unlisted
tokens see no repos or project metadata.

Rules grant repositories, not vaults. Under an enabled policy every vault is
visible to the admin token only: the query token and unauthenticated callers
read no vault note, tag, link or statistic, even when a rule pattern happens to
match a vault's path. They are refused by `note_get`, `backlinks`,
`brain_broken_links`, `brain_orphan_documents`, `brain_topic_clusters`,
`brain_tag_graph`, `brain_doc_stats` and the `brain_memory_*` tools, and by the
matching gRPC RPCs and `ListVaultsJson`. `ListProjectsJson` returns only
explicitly granted project rows and filters their member repos to the caller's
repo visibility; with no project grant it returns `[]`. `ListReposJson`
returns only visible repositories and withholds local paths and URL credentials.
`stale_check` (MCP and gRPC `StaleCheck`) and `RepoStates` do the same: they
omit the checkout path and return each URL without userinfo, query or fragment.
A local or `file://` URL is returned empty, and the `stale_check` summary
names that repository by its uid instead. The `_meta.index_compatibility` rows on
every response and the repository named in `brain_diff` and `affected_tests`
errors follow the same rule.
`RepoStates` differs in one case: it gives a restricted caller an scp-style
remote (`git@host:owner/repo.git`) as `ssh://host/owner/repo.git`, so a hybrid
client still pairs it with a local checkout of the same remote. Local and
`file://` URLs stay withheld, so a server repository indexed from a local path
does not pair with a local checkout for a restricted token.
`brain_search`
still answers, with code symbols only: no note or tag rows, no taxonomy alias
expansion and no note totals. `HealthCheck` returns no watcher detail to these
callers (no kind, target, start time, age or owner), only a `withheld` marker
when a watcher is running. It also leaves the database path, the path
fingerprint and the instance id empty for them, because both identifiers are
derived from the path and would confirm a guessed one. A refusal names no
vault, so a hidden vault cannot be told from one that does not exist.
Responses to these callers carry `_meta.index_compatibility.vault_scope:
"withheld"`; `index_compatibility.scope` says which repositories the
compatibility lists cover, and `vault_scope` says vault content was out of
scope. While a watcher batch is publishing, the response still says so but
lists no note paths (`in_flight_note_paths_withheld: true`).

Authenticated server and replica startups warn on stderr and in the daemon log
when no authorization rules are enabled. Use the intended `--config` on the
server and its replicas. The daemon loads the effective authorization rules at
startup. A config reload that changes those rules is refused and logged, so
apply rule changes by restarting the daemon.

When rules are enabled and the server holds vaults, startup diagnostics explain
that vault reads are admin-only. The server also logs this scope when a new vault
is registered. `nestweaver config validate` checks vault declarations in the
config and points out rule patterns that match a declared vault without matching
a repository. To serve a vault to callers with restricted tokens, use a separate
server instance.

The loopback web UI (`nestweaver ui`) binds `127.0.0.1` and serves requests
without a caller identity. The standalone UI and daemon `ServeUi` refuse to
start when either authorization rule table has entries. Use an authorized CLI
or MCP client for access under those rules. Instances with no rule entries can
start the UI as usual, including instances with role tokens alone.

On a trusted machine where every loopback client may read all repositories,
projects, and vaults served by the UI, set `allow_unrestricted_loopback_ui =
true` under `[authz]` in the instance config. This opt-in defaults to false and
takes effect after a daemon restart. RPC and MCP requests still enforce the
configured authorization rules.

The server accepts one query token, configured with `--auth-token`. Use that
same token as the key in both rule tables when granting repository and project
access to the query caller. Adding more keys to either table creates no
additional authenticated callers. Configure the separately privileged
administrator with `--admin-token`.

```toml
[authz.rules]
# Replace the placeholder with the value configured for --auth-token.
# Match the stored repository URL, including its scheme, or the repository UID.
"example-query-token" = ["https://github.com/acme/frontend*", "https://github.com/acme/design-*"]

[authz.project_rules]
# Use the same query token. Admins can find exact project UIDs with
# nestweaver list-projects --json.
"example-query-token" = ["proj:default:0123456789ab"]
```

Each tool declares whether it can enforce repository visibility or must refuse
before computing a graph-wide answer. Enabling a rule does not make global
aggregates safe through row filtering alone. Repository-scoped callers are
refused for `brain_context`, `code_context`, `project_context`, `dead_code`,
`hub_nodes`, `bridge_nodes` and `regex_search` before traversal: their global
rankings, topology or totals cannot be made safe by removing hidden rows. The
ten vault tools (`note_get`, `backlinks`, `brain_broken_links`,
`brain_orphan_documents`, `brain_topic_clusters`, `brain_tag_graph`,
`brain_doc_stats`, `brain_memory_lint`, `brain_memory_consolidate` and
`brain_memory_related`) are refused the same way. Unrestricted/admin callers
retain these tools.

With repository authorization enabled, `brain_status` (including both typed
and JSON status RPCs) requires an administrator: host paths, runtime activity
and embedding telemetry describe the whole instance. Raw-path implicit-project
preview also requires an administrator, including `dry_run=true`; query and
anonymous identities are refused before the path is examined. Admin preview
remains read-only, and applying a plan still takes the writer gate.

An absent or empty policy preserves the existing local status and preview
behavior. Admin identities retain full operational status.

#### `[[links]]` — Cross-repo relationships

Declare how repos communicate. This is how NestWeaver knows that your
React app talks to your Node.js backend, or that your mobile app connects
to firmware over BLE.

```toml
[[links]]
from = "frontend"                 # repo name (last segment of URL)
to = "backend"
type = "http-api"                 # see link types below
description = "React app calls backend REST API"
endpoints = ["/api/users", "/api/sessions", "/api/devices"]

[[links]]
from = "mobile-app"
to = "device-firmware"
type = "ble"
description = "App connects to device via BLE UART"
identifiers = ["6E400001-B5A3-F393-E0A9-E50E24DCCA9E"]
```

**Link types** (any string is accepted, these are conventions):

| Type | Use for |
|------|---------|
| `http-api` | REST/HTTP communication between services |
| `grpc` | gRPC/protobuf communication |
| `graphql` | GraphQL API |
| `ble` | Bluetooth Low Energy |
| `websocket` | WebSocket connections |
| `shared-db` | Services sharing a database |
| `event-bus` | Message queue, pub/sub, event-driven |
| `shared-types` | Shared type/schema package |

**Optional fields:**

```toml
[[links]]
from = "frontend"
to = "backend"
type = "http-api"
description = "..."
endpoints = ["/api/users"]       # API route patterns
identifiers = ["UUID-HERE"]      # Protocol identifiers (BLE UUIDs, etc.)
contract = "openapi/api.yaml"    # Path to shared contract/schema
```

#### `[[features]]` — Cross-cutting feature bundles

Group entry points across repos into named features. When an agent says
"I'm working on device pairing," NestWeaver returns context from all
relevant repos.

```toml
[[features]]
name = "device-pairing"
description = "Device discovery, BLE pairing, and registration"
repos = ["mobile-app", "device-firmware", "backend"]
entry_points = ["BLEProvider", "connectToDevice", "registerDevice"]

[[features]]
name = "user-auth"
description = "Login, signup, password reset, session management"
repos = ["frontend", "backend"]
entry_points = ["LoginForm", "useAuth", "authMiddleware", "createSession"]
```

Then query by feature:

```sh
nestweaver context --feature device-pairing --config ./nestweaver-instance.toml --db ./project.lbug
```

#### `[schema_extensions]` — Custom node properties

Add custom properties to node types (additive only — cannot remove or
redefine core properties).

```toml
[schema_extensions]
extra_node_properties = { Symbol = { team_owner = "string", deprecated = "bool" } }
```

#### `[response]` — Inline bodies in context answers

```toml
[response]
inline_body_threshold = 0.75   # default
inline_max_body_tokens = 800   # default
```

| Field | Default | Description |
|-------|---------|-------------|
| `inline_body_threshold` | `0.75` | Minimum normalized relevance (0.0–1.0) a result must reach before its body is embedded inline. |
| `inline_max_body_tokens` | `800` | Per-body cap in estimated tokens (characters / 4). |

#### `[limits]` — Default page size

```toml
[limits]
default_result_limit = 100
```

`default_result_limit` (1–1000) replaces the built-in page size a command uses
when `--limit` / `limit` is not passed. Unset, each command keeps its own
default: `search` 10, `brain search` 20, `brain context` 30, and 50 for the
commands whose builtin is the general result limit.

#### `[cache]` — MCP response cache

```toml
[cache]
max_size_mb = 256   # default
```

Total size in MiB of the MCP response cache before least-recently-used entries
are evicted.

#### `[seed_resolution]` — Seed candidate scoring

Controls how candidate seeds are scored before the graph walk, so a production
symbol wins over a same-named test mirror.

```toml
[seed_resolution]
kind_priority = ["Class", "Interface", "Function"]

[[seed_resolution.path_deboost]]
prefix = "/playwright/"   # substring of the "/"-prefixed, lowercased path
factor = 0.2

[[seed_resolution.path_deboost]]
suffix = ".stories.tsx"   # case-sensitive path suffix
factor = 0.3
```

- `path_deboost` rules multiply a candidate's score when its `file_path`
  matches `prefix` (substring) or `suffix` (one of the two per rule). A factor
  below 1.0 deboosts and above 1.0 boosts; factors are clamped to 0.0–10.0 and
  several matching rules multiply.
- Without a `[seed_resolution]` section a built-in list deboosts common test
  directories (`/playwright/`, `/__tests__/`, `/tests/`, `/fixtures/`, …).
  **A `[seed_resolution]` section replaces that list:** list every rule you
  want, including the built-in ones you still need.
- `kind_priority` breaks ties between equally scored candidates, earlier kinds
  first. The default order is `Class`, `Interface`, `TypeAlias`, `Method`,
  `Function`, `Constant`, `Property`, `Variable`, `Module`, `Enum`, `Trait`,
  `Extension`.

Server-only sections (`[server]`, `[server.indexing]`, `[[upstream]]`) are
documented in [Server Mode](../server-mode.md).

### Change detection

Indexing skips a file when its cached metadata proves it has not changed. That
check compares the file's **modification time in nanoseconds** and its **size**;
only when one of those moves is the file read and content-hashed.

Both parts matter, and neither is redundant:

- **Nanoseconds.** The timestamp used to be truncated to whole seconds, so any
  edit landing in the same second as the cached value compared equal and the
  file was classified unchanged. Because the cached value then kept matching, it
  stayed misclassified on every later index — it never self-healed; only a
  further mtime change recovered it.
- **Size.** How much sub-second precision you actually get is platform-
  dependent. On macOS/APFS it is effectively per-write (measured: 200 rapid
  writes, 200 distinct stamps). On Linux the VFS stamps mtime from a clock
  updated once per jiffy, so the granularity there is ~1–10ms depending on
  `CONFIG_HZ`, not 1ns. On filesystems with no sub-second field at all (HFS+,
  ext3, FAT, some network mounts) it stays whole seconds. Size is what still
  catches size-changing edits on every one of those.

What remains uncovered is an edit inside a single timestamp tick that also
leaves the size byte-for-byte identical — Git's "racily clean" case. Bounding it
completely requires a per-run index timestamp, the way Git bounds its window by
the index file's own mtime.

An over-sensitive timestamp is safe here. If a filesystem reports a sub-second
value that moves when nothing changed, the file falls through to the content
hash, compares equal, and is reported unchanged — it costs a read, not a wrong
answer. (This is why Git's caution about `USE_NSEC` on CEPH/CIFS/NTFS/UDF does
not transfer: there, an erroneous value makes Git report a file dirty.) The
observed stat is then written back, so the file is not re-hashed on every
subsequent index.

#### Upgrading

The change-detection sidecar (`<db>.filemeta.json`) is versioned, and the
nanosecond change moves it to **v3**. A v2 entry stores seconds in the field v3
reads as nanoseconds, so it is **discarded rather than reinterpreted** —
reusing it would be indistinguishable from a real edit.

**The first index after upgrading is therefore a full re-index of every existing
database.** This is a deliberate fail-open: it costs one re-index and can never
mis-classify a file. `resolution_cache::CACHE_VERSION` is bumped in lockstep for
the same reason. Embeddings are keyed separately and are **not** invalidated, so
no re-embed is required.

Integrators implementing `ContentReader` should note the trait method is now
`file_meta_nanos` and must return nanoseconds. It was renamed because the tuple
shape did not change: an implementation still returning seconds would otherwise
compile, write seconds into a valid v3 cache, and silently keep the bug.

### `[indexing]` (optional)

Source code and Markdown notes have independent size policies. Source files
default to 2 MiB; notes default to 1 MiB. Either ceiling can be raised for
unusually large, legitimate files:

```toml
[indexing]
max_source_file_bytes = 8388608 # 8 MiB
max_note_bytes = 2097152        # 2 MiB
```

The accepted range for both keys is 1 KiB through a fixed 64 MiB safety
ceiling; invalid values fail config loading rather than being clamped.
This policy applies to every markdown walk: daemon vault-repo workers,
`brain add` / `brain refresh`, `brain watch`,
publication materialization, and MCP `brain_add_source`. A configless `brain
watch` / `brain add` against a running daemon inherits that daemon's
`max_note_bytes` (zero on the RPC means inherit, matching
`max_source_file_bytes`). Naming `--config` sends that file's value.
Notes above **50%** of `max_note_bytes` are listed on `brain status` and
`brain refresh` (`notes_near_size_limit`) so a growing note is visible
before it drops out of the graph. Notes above the limit are skipped and
disclosed as `skipped_notes`. Every policy skip is reported by `nestweaver
index`; use `--json` for a typed terminal result or `--fail-on-skip` when CI
must reject degraded coverage.

#### Trigram pre-filter

`regex-search` uses a trigram posting table when one exists and falls back to a
full scan otherwise. Set `with_trigrams` so indexing keeps that table fresh
instead of relying on the flag being remembered on every run:

```toml
[indexing]
with_trigrams = true
```

`with_trigrams` is the master switch for whether trigram acceleration is
maintained at all. **It no longer means "refresh during indexing."** Maintenance
is owned by a reconcile loop in the daemon; see below.

Defaults to `false`, preserving the opt-in storage cost. Precedence for one-off
runs:

| Invocation | Result |
| --- | --- |
| `index` with no `--config` | inherits the DAEMON's setting |
| `index --config <path>` | that config decides |
| `index --with-trigrams` | refreshes, whatever any config says |
| `index --no-trigrams` | skips, even when a config enables it |
| `index --rebuild-trigrams` | full rebuild; implies a refresh |
| `index --no-trigrams --rebuild-trigrams` | rejected — contradictory |

The first row matters: the policy is carried over the daemon RPC as a
three-state value (inherit / on / off), not a bool. A bool could not
distinguish "the caller said no" from "the caller said nothing", so a configless
`index` against a daemon configured with `with_trigrams = true` used to send
`false` and the daemon discarded its own configuration. The MCP index path
inherits for the same reason — it has no flags with which to state a policy.

A refresh failure never fails an otherwise successful index: a stale posting
table is detected and bypassed at query time, so the cost is a slower
`regex-search`, not a wrong one.

##### Who refreshes trigrams

The daemon runs a **reconcile loop** that drains pending trigram work on an
interval. Writers do not refresh; they only enqueue.

```toml
[indexing]
with_trigrams = true
trigram_reconcile_interval = "30s"   # default; "0" disables the loop
```

| Field | Default | Description |
|-------|---------|-------------|
| `trigram_reconcile_interval` | `"30s"` | How often the daemon drains pending trigram work. Humanized duration (`"30s"`, `"5m"`); a bare `"0"` disables the loop. Gated on `with_trigrams`. An unparseable value fails config loading rather than silently disabling maintenance. |

This is why the loop exists rather than each writer refreshing. Invalidation was
already universal and transactional — the store's own write path marks a scope
dirty inside the mutating transaction, so no caller can forget. What was missing
was anything that *drained* that queue: the refresh ran only as a side effect of
two write handlers, so the vault-refresh path and both file watchers enqueued
work nobody picked up, and their scopes stayed dirty until an unrelated repo
index happened to run. That is a transactional outbox with no relay, and a
level-triggered design invoked edge-triggered.

Consequences worth knowing:

- **An index no longer refreshes trigrams implicitly.** Explicit intent still
  wins: `index --with-trigrams` and `--rebuild-trigrams` refresh inline, which
  is what CI and scripted reindex want. `--no-trigrams` still forces none.
- **The CI-only direct-store test build still refreshes inline**, because no
  daemon exists there to drain for it. Release binaries always go through the
  daemon.
- **The file watchers need no trigram handling at all.** They mutate, the
  mutation enqueues, the loop drains. Refreshing per watcher batch would run a
  punishing duty cycle: refresh cost is dominated by fixed overhead (measured
  ~918ms for 2 changed nodes) while the watcher debounces into ~2s batches.
- Inspect the current state with `regex-search --json`, which reports
  `ready_scopes`, `dirty_scopes`, `error_scopes`, `stale_index` and
  `scanned_fallback`.

## Manifest Parsing (automatic)

When you run `nestweaver index`, NestWeaver automatically reads the manifest
file at the root of each repo and extracts the package name (what the repo
publishes) and its dependencies (what it consumes). This data powers the
high-confidence layer of `suggest-links`.

### Supported formats

**package.json** (npm / Node.js):
```json
{
  "name": "@myorg/api-client",
  "dependencies": { "@myorg/shared-types": "^2.0.0", "axios": "^1.6.0" },
  "devDependencies": { "jest": "^29.0.0" }
}
```
Extracts: `name` as package identity, keys from `dependencies`,
`devDependencies`, and `peerDependencies` as dependency list.

**go.mod** (Go modules):
```
module github.com/myorg/api-service

require (
    github.com/myorg/shared-lib v1.2.0
    github.com/gin-gonic/gin v1.9.1
)
```
Extracts: `module` as package identity, `require` entries as dependencies.

**Cargo.toml** (Rust / Cargo):
```toml
[package]
name = "my-service"

[dependencies]
my-shared-types = { path = "../shared-types" }
serde = "1"
```
Extracts: `[package] name` as identity, keys from `[dependencies]`,
`[dev-dependencies]`, and `[build-dependencies]`.

**pyproject.toml** (Python PEP 517+):
```toml
[project]
name = "my-data-pipeline"
dependencies = ["myorg-shared-models>=1.0.0", "fastapi>=0.104.0"]
```
Extracts: `[project] name` as identity, `[project] dependencies` entries
(package name parsed before version specifier).

**requirements.txt** (Python legacy):
```
myorg-shared-models>=1.0.0
fastapi>=0.104.0
```
Extracts: dependency names only (no package identity — requirements.txt
doesn't declare what the repo publishes).

### How it works

The parsed data is saved as a JSON sidecar (`<db>.manifests.json`) and
loaded by `suggest-links`. When repo A's dependency list includes repo B's
package name, a high-confidence `package-dependency` link is suggested. Every
recognised root manifest in a repo contributes (for example both `package.json`
and `Cargo.toml`): their dependencies are unioned, and a dependency matches any
of the repo's package names, not only the first manifest's.

See `examples/manifests/` for complete examples of each format.

## How cross-repo relationship detection works

`suggest-links` uses three detection layers in order of confidence:

1. **Manifest dependencies (high confidence)** — If repo A's manifest declares
   a dependency on repo B's package name, that is a direct, authoritative link.
   These are emitted first and marked `high` confidence.

2. **Instance config `[[links]]` (authoritative)** — You can declare protocol-level
   relationships that can't be auto-detected: HTTP API endpoints, BLE UUIDs,
   shared databases, message queues, etc. These are the relationships that have
   no structural representation in source code, so they must be stated explicitly.

3. **IDF-filtered shared symbol names (low confidence)** — Symbols with the same
   name across repos may indicate a shared contract. Noise names (e.g., `get`,
   `main`, `config`), common framework patterns (e.g., `ButtonProps`,
   `useContext`), and names that appear in too many repos (IDF threshold) are
   filtered out. At least two non-noise shared symbols with sufficient specificity
   are required before a link is suggested.

Use `[[links]]` in your instance config for relationships that manifest parsing
and name matching cannot detect — primarily protocol-level connections like HTTP
API routes, BLE UUIDs, WebSocket channels, and shared databases.

## Bootstrapping with suggest-links

Don't know how your repos relate? After indexing, NestWeaver can analyze
the graph and suggest relationships:

```sh
# Index all your repos into one database
nestweaver index --repo ./frontend --db ./all.lbug
nestweaver index --repo ./backend --db ./all.lbug
nestweaver index --repo ./mobile-app --db ./all.lbug

# Ask NestWeaver to suggest links and features
nestweaver suggest-links --db ./all.lbug
```

Output:

```toml
# Suggested links (review and add to your instance config)

# Manifest dependency detected (high confidence)
[[links]]
from = "frontend"
to = "backend"
type = "package-dependency"
description = "Depends on @myorg/backend (from manifest)"
# Confidence: high

# Shared symbol names detected (low confidence)
[[links]]
from = "frontend"
to = "shared-types"
type = "shared-types"
description = "Both repos reference: UserProfile, Session, AuthToken"
# Confidence: medium (3 shared symbols)

# Suggested features (review and add to your instance config)

[[features]]
name = "userprofile"
description = "Shared functionality between frontend and shared-types"
repos = ["frontend", "shared-types"]
entry_points = ["UserProfile", "Session", "AuthToken"]
```

Review the suggestions, edit as needed, and paste into your config.

## Viewing config

```sh
# List declared links
nestweaver list-links --config ./nestweaver-instance.toml

# List declared features
nestweaver list-features --config ./nestweaver-instance.toml
```

## Storage engine tuning (advanced)

Write-capable database opens use a hardened engine configuration. The defaults
are chosen for safety, not throughput, and **the thread bound is a correctness
setting, not a performance one**.

| Variable | Default | Effect |
| --- | --- | --- |
| `NESTWEAVER_LBUG_MAX_THREADS` | `1` | Engine thread-pool size (`0` = library auto). |
| `NESTWEAVER_LBUG_BUFFER_POOL_BYTES` | auto | Buffer pool size in bytes. A larger pool avoids eviction when the working set fits. |
| `NESTWEAVER_LBUG_AUTO_CHECKPOINT` | on | Set `0`/`false`/`off` to defer WAL-size-triggered checkpoints. Bulk COPY commits still checkpoint because those rows need the checkpoint to survive restart. |

> **Raising `NESTWEAVER_LBUG_MAX_THREADS` re-opens a known crash window.**
> The storage engine's optimistic page read has no reader pinning on native
> builds, so an eviction racing a concurrent read is an unguarded SIGSEGV. The
> race requires concurrency inside the engine; capping the pool at `1` is what
> removes it, and `1` is the only value that fully eliminates it. This crash is
> what began a reported incident in which a vault went from 752 notes to 1 —
> recovered only because the write-ahead log had not yet checkpointed.
>
> Read-only opens keep full parallelism and are unaffected. The measured cost
> of the cap on the write path was negligible (index throughput 55 s vs 58 s;
> bulk load is already single-threaded), so raise it only if you have measured
> a real query-latency cost on your own workload, and accept the crash risk
> knowingly.

Deferring auto-checkpoints reduces exposure to a separate upstream defect: the
string-corruption trigger needs several checkpoint-separated segments, so
deferring during a bulk load makes it less likely. Corruption is detected and
reported rather than silently returned in either case.

> **Deferring checkpoints trades durability for that.** A full index loads
> symbols with a bulk `COPY`, and the engine makes copied rows durable only
> through the checkpoint that follows it; the write-ahead log holds no row
> records for them. With auto-checkpoints deferred, those rows stay
> non-durable until a later checkpoint, and a crash before then loses them.
> Defer only on a database you can rebuild with a forced re-index.

## Daemon, watcher, and MCP server coexistence

All write operations route through the daemon process, which holds the single
write connection to the database. LadybugDB (the storage engine) supports
single-writer, multiple-reader (SWMR) access — the daemon writes while MCP
servers and CLI commands read concurrently via read-only connections.

**How it works:**

1. The daemon auto-starts when any CLI write command or MCP server needs it.
   It holds the write lock for its lifetime and exits after 1 hour of idle.
2. The file-watcher (`nestweaver brain watch`) runs inside the daemon process,
   sharing the daemon's write connection for incremental updates. Watching does
   not require an instance config — without one, the daemon falls back to a
   built-in denylist of unsafe roots. `nestweaver watch --force` replaces an
   already-running watcher (e.g. one orphaned by a killed `watch` CLI) instead
   of failing; a direct (non-daemon) watcher is only used when no daemon is
   running, and if it can't take the DB write lock the error tells you to stop
   the daemon first.
3. MCP servers open the database read-only and route write operations
   (like `brain_add_source`) through the daemon's gRPC service.
4. CLI read commands open the database read-only. CLI write commands
   (index, brain add, materialize-projects, etc.) send RPCs to the daemon.
5. Multiple MCP servers, CLI commands, and IDE integrations can share the
   same database concurrently without lock contention.

**Recommended workflow:**

```sh
# The daemon starts automatically — no manual setup needed.
# Just use the CLI or MCP server; the daemon manages itself.
nestweaver mcp --db ./brain.lbug
```

No extra configuration is required — the coexistence is handled automatically.

## Full example

Here's a complete config for a multi-repo project with a web client,
mobile app, backend service, and IoT firmware:

```toml
instance_id = "acme-platform"

[snapshot_storage]
backend = "local"
path = "~/.local/share/nestweaver/acme/snapshots"

[workspace]
backend = "local"
path = "~/.local/share/nestweaver/acme/workspace"

[inference]
endpoint = "http://localhost:11434"
embedding_model = "nomic-embed-text"
summary_model = "qwen2.5-coder:7b"

[git]
credential_method = "gh"

# Repositories
[[repos]]
url = "https://github.com/acme/web-client"

[[repos]]
url = "https://github.com/acme/mobile-app"

[[repos]]
url = "https://github.com/acme/api-service"

[[repos]]
url = "https://github.com/acme/device-firmware"

# How repos communicate
[[links]]
from = "web-client"
to = "api-service"
type = "http-api"
description = "React web app calls REST API"
endpoints = ["/api/users", "/api/devices", "/api/sessions"]

[[links]]
from = "mobile-app"
to = "api-service"
type = "http-api"
description = "React Native app calls REST API"
endpoints = ["/api/users", "/api/devices", "/api/sessions"]

[[links]]
from = "mobile-app"
to = "device-firmware"
type = "ble"
description = "App connects to device via BLE"
identifiers = ["6E400001-B5A3-F393-E0A9-E50E24DCCA9E"]

[[links]]
from = "api-service"
to = "device-firmware"
type = "http-api"
description = "Backend pushes OTA updates to devices"
endpoints = ["/api/firmware/update"]

# Cross-cutting features
[[features]]
name = "device-onboarding"
description = "Device discovery, BLE pairing, cloud registration, initial config"
repos = ["mobile-app", "device-firmware", "api-service"]
entry_points = ["BLEScanner", "pairDevice", "registerDevice", "initConfig"]

[[features]]
name = "user-auth"
description = "Login, signup, OAuth, session management"
repos = ["web-client", "mobile-app", "api-service"]
entry_points = ["LoginForm", "useAuth", "authMiddleware", "refreshToken"]

[[features]]
name = "data-sync"
description = "Real-time data sync from device to cloud to clients"
repos = ["device-firmware", "api-service", "web-client", "mobile-app"]
entry_points = ["sendReading", "ingestData", "useRealtimeData", "DataStream"]

[[features]]
name = "ota-updates"
description = "Over-the-air firmware update pipeline"
repos = ["api-service", "device-firmware"]
entry_points = ["publishFirmware", "checkForUpdate", "applyUpdate"]
```

## Projects

Projects aggregate notes, symbols, and components into named units that span
repos and vaults. They enable unified retrieval via `project_context`.

```toml
[[projects]]
name = "device-onboarding"
description = "End-to-end device onboarding flow"
aliases = ["onboarding", "DO"]
vault_folder = "Projects/device-onboarding"
repos = ["mobile-app", "device-firmware", "api-service"]
features = ["device-onboarding"]
components = ["ble-scanner", "device-registry"]

[[projects]]
name = "platform"
description = "Top-level platform composite"
components = ["device-onboarding", "user-auth"]
```

### Project fields

| Field | Required | Description |
|-------|----------|-------------|
| `name` | yes | Project name (used for lookup and UID generation) |
| `description` | no | Human-readable description |
| `aliases` | no | Alternative names for this project (e.g., `["DO", "Device Onboarding"]`) |
| `vault_folder` | no | Vault folder whose notes belong to this project |
| `repos` | no | Repos whose symbols belong to this project |
| `features` | no | Feature bundles to include |
| `components` | no | Sub-projects (for composites) |
| `parent` | no | Parent project name |
| `tags` | no | Tags associated with this project |
| `wiki_sources` | no | External wiki content to ingest via MCP |
| `external_refs` | no | Links to external tools (Jira, Figma, etc.) |

### Implicit project detection

If your vault has a `Projects/<slug>/` folder containing a `<slug>.md` entry
note, NestWeaver detects it as an implicit project during vault indexing.

Detection never follows a symlink, as vault indexing does not: a project folder,
an entry note or a container folder that is a symlink (including a dangling one)
is not a project. `nestweaver detect-implicit-projects --dry-run` lists these as
`skipped_symlink` (each with its `position`: `container`, `folder` or
`entry_note`), separate from folders skipped for a missing entry note.

## Cross-Domain Configuration

Control how NestWeaver bridges notes to code symbols.

```toml
[cross_domain]
stoplist_extend = ["Platform", "Service", "Manager"]
min_symbol_name_length = 4
```

| Field | Default | Description |
|-------|---------|-------------|
| `stoplist_extend` | `[]` | Words to add to the built-in stoplist |
| `stoplist_replace` | `null` | If set, replaces the built-in stoplist entirely |
| `min_symbol_name_length` | `4` | Minimum symbol name length for bridging |

## MCP Servers (for wiki ingestion)

Declare external MCP servers that NestWeaver can call to fetch wiki content.

```toml
[[mcp_servers]]
name = "confluence"
command = "npx"
args = ["-y", "@anthropic/confluence-mcp"]

[mcp_servers.env]
CONFLUENCE_URL = "https://yoursite.atlassian.net"
CONFLUENCE_API_TOKEN = "your-token"
```

Projects reference MCP servers in their `wiki_sources`:

```toml
[[projects.wiki_sources]]
label = "Architecture Doc"
mcp_server = "confluence"
tool = "get_page_content"
args = { pageId = "12345" }
```

## Scheduled wiki refresh

`materialize-projects` only ingests wiki content when run explicitly. Wiki
pages edited by collaborators cause graph drift over time. To keep wiki
content fresh, set up a periodic refresh using your platform's scheduler.

### Option A: watcher flag (logs the interval, pair with cron/launchd)

The `--refresh-wiki-hours` flag on `watch` and `brain watch` records the
intended refresh cadence. Pair it with an external scheduler that runs
`materialize-projects` on the same interval:

```sh
nestweaver brain watch ~/notes --db ./brain.lbug \
  --refresh-wiki-hours 6 --config ./nestweaver-instance.toml
```

### Option B: cron (Linux)

```cron
# Re-fetch wiki sources every 6 hours
0 */6 * * * /usr/local/bin/nestweaver materialize-projects \
  --config /path/to/nestweaver-instance.toml \
  --db /path/to/main.lbug
```

### Option C: launchd (macOS)

Save as `~/Library/LaunchAgents/com.nestweaver.wiki-refresh.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.nestweaver.wiki-refresh</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/local/bin/nestweaver</string>
        <string>materialize-projects</string>
        <string>--config</string>
        <string>/path/to/nestweaver-instance.toml</string>
        <string>--db</string>
        <string>/path/to/main.lbug</string>
    </array>
    <key>StartInterval</key>
    <integer>21600</integer>
    <key>StandardOutPath</key>
    <string>/tmp/nestweaver-wiki-refresh.log</string>
    <key>StandardErrorPath</key>
    <string>/tmp/nestweaver-wiki-refresh.log</string>
</dict>
</plist>
```

Load it:

```sh
launchctl load ~/Library/LaunchAgents/com.nestweaver.wiki-refresh.plist
```

### Option D: systemd timer (Linux)

Create `/etc/systemd/user/nestweaver-wiki-refresh.service`:

```ini
[Unit]
Description=NestWeaver wiki source refresh

[Service]
Type=oneshot
ExecStart=/usr/local/bin/nestweaver materialize-projects \
  --config /path/to/nestweaver-instance.toml \
  --db /path/to/main.lbug
```

Create `/etc/systemd/user/nestweaver-wiki-refresh.timer`:

```ini
[Unit]
Description=Refresh NestWeaver wiki sources every 6 hours

[Timer]
OnBootSec=5min
OnUnitActiveSec=6h

[Install]
WantedBy=timers.target
```

Enable:

```sh
systemctl --user enable --now nestweaver-wiki-refresh.timer
```
